//! Live steering: a follow-up from the person a turn answers reaches that turn while it runs,
//! before its next model step; a barge-in cancels the turn and its mailbox at once and the next
//! message starts fresh; and the active-turn snapshot shows each conversation's turn until it
//! is done.

use crate::common::*;
use ouro_arc::TurnStatus;
use ouro_core::exec::{CancelToken, Clock, ManualClock, Trust};
use ouro_core::policy::MemoryApprovalStore;
use ouro_core::telemetry::{MemorySink, TelemetryEvent};
use ouro_core::{
    Effect, Message, ModelEvent, StopReason, ToolCall, ToolContext, ToolDescriptor, ToolExecutor,
    ToolOutcome,
};
use ouro_mind::testing::ScriptedModel;
use ouro_sense_host::config::{SenseBinding, TransportBinding};
use ouro_sense_host::host::{Copies, Refusal, Said, Say, Told};
use ouro_sense_host::runner::{
    ApprovalDecision, ApprovalPrompt, CoreTurnRunner, TurnReply, TurnRequest, TurnRunner,
};
use ouro_sense_host::steer::{self, ActiveTurn, QUEUE_MODE, STEER_MODE, SteerError, SteerReceipt};
use ouro_sense_sdk::*;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{RecvError, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type RunFn = dyn Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync;
type ResumeFn = dyn Fn(&ApprovalDecision, &CancelToken) -> TurnReply + Send + Sync;

/// A runner the test scripts, which also sees the token a resumed turn runs with.
struct Scripted {
    run: Box<RunFn>,
    resume: Box<ResumeFn>,
}

impl Scripted {
    fn new(
        run: impl Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync + 'static,
    ) -> Arc<Self> {
        Self::with_resume(run, |_, _| TurnReply::Silent)
    }

    fn with_resume(
        run: impl Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync + 'static,
        resume: impl Fn(&ApprovalDecision, &CancelToken) -> TurnReply + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            run: Box::new(run),
            resume: Box::new(resume),
        })
    }
}

impl TurnRunner for Scripted {
    fn run(&self, req: &TurnRequest, on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        if !req.cancel.may_ask() {
            return TurnReply::Silent;
        }
        (self.run)(req, on_delta)
    }

    fn resume(&self, _session_id: &str, d: &ApprovalDecision, cancel: &CancelToken) -> TurnReply {
        (self.resume)(d, cancel)
    }
}

pub(crate) fn dm(key: &str, text: &str) -> InboundParams {
    inbound("chat-dm", "c1", "alice-ext", key, text)
}

/// `p`, asking outright to steer the turn running in its conversation, as sense-ahp does.
fn steering(mut p: InboundParams) -> InboundParams {
    p.transport_meta = json!({"mode": STEER_MODE});
    p
}

/// `p`, asking to wait for a turn of its own rather than steer the running one.
fn queued(mut p: InboundParams) -> InboundParams {
    p.transport_meta = json!({"mode": QUEUE_MODE});
    p
}

pub(crate) fn connected(rig: &Rig, caps: Capabilities) -> (SenseClient, Arc<Recorder>) {
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
    assert!(client.wait_connected(T));
    (client, rec)
}

#[test]
fn busy_chat_takes_a_hundred_joins_and_the_owner_gets_another_sense_at_once() {
    let gate = Arc::new(Gate::default());
    let g = gate.clone();
    let rig = rig_with(
        Scripted::new(move |req, _| {
            if req.text == "stay here" {
                g.pass();
                let heard = req.cancel.take_steering();
                g.pass();
                return TurnReply::Text(heard.join(","));
            }
            TurnReply::Text(req.text.clone())
        }),
        |_| {},
    );
    let (owner, answer) = connected(&rig, text_caps());
    let (other, heard) = connect(&rig.host, "voice", "tok-voice", text_caps());
    assert!(other.wait_connected(T));
    let message = |key: &str, text: &str| inbound("phone", "other", "+15550100", key, text);
    other.send_inbound(&message("start", "stay here")).unwrap();
    gate.wait_reached(1);
    let words: Vec<_> = (0..100).map(|i| format!("follow-up-{i}")).collect();
    for word in &words {
        let ack = other.send_inbound(&message(word, word)).unwrap();
        assert!(ack.accepted && ack.seq.is_some() && !ack.duplicate);
    }
    gate.release();
    gate.wait_reached(2);
    rig.host.turn_saved("voice:phone:start");
    assert_eq!(rig.store.joined_to("voice:phone:start").unwrap().len(), 100);
    assert_eq!(rig.host.intake_snapshot()["turns"][0]["joined"], 100);
    assert!(
        other
            .send_inbound(&message(&words[0], &words[0]))
            .unwrap()
            .duplicate
    );
    assert!(
        owner
            .send_inbound(&dm("hello", "are you there"))
            .unwrap()
            .accepted
    );
    wait_for("the owner's reply before the first turn ends", || {
        answer.texts() == ["are you there"]
    });
    gate.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(heard.texts(), [words.join(",")]);
    for word in words {
        assert_eq!(
            status(&rig, &format!("voice:phone:{word}")),
            Some(TurnStatus::Completed)
        );
    }
    owner.shutdown();
    other.shutdown();
}

#[test]
fn busy_chat_yields_its_slot_to_the_next_chat_without_refusing_waiting_messages() {
    let gate = Arc::new(Gate::default());
    let g = gate.clone();
    let rig = rig_with(
        Scripted::new(move |req, _| {
            if req.text == "first" {
                g.pass();
            }
            TurnReply::Text(req.text.clone())
        }),
        |cfg| cfg.max_queued_turns = 1,
    );
    let (client, rec) = connected(&rig, text_caps());
    client.send_inbound(&dm("a", "first")).unwrap();
    gate.wait_reached(1);
    client.send_inbound(&queued(dm("b", "second"))).unwrap();
    let next = inbound("chat-dm", "c2", "bob-ext", "c", "another chat");
    assert!(client.send_inbound(&next).unwrap().accepted);
    assert_eq!(snapshot(&rig).len(), 1);
    assert_eq!(status(&rig, "chat:chat-dm:c"), Some(TurnStatus::Pending));
    let stranger = inbound("chat-dm", "elsewhere", "unknown", "d", "let me in");
    assert_eq!(
        client.send_inbound(&stranger),
        Err(ClientError::Backpressure)
    );
    let load = rig.host.intake_snapshot();
    assert!(load["since_ms"].is_u64());
    assert_eq!(load["waiting"], 1);
    assert_eq!(load["refused"], 1);
    gate.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), ["first", "another chat", "second"]);
    let load = rig.host.intake_snapshot();
    assert!(load["since_ms"].is_null());
    assert_eq!(load["refused"], 0);
    client.shutdown();
}

#[test]
fn a_strangers_flood_is_limited_while_turns_are_free_and_never_shuts_out_someone_known() {
    let gate = Arc::new(Gate::default());
    let g = gate.clone();
    let rig = rig_with(
        Scripted::new(move |req, _| {
            if req.text == "first" {
                g.pass();
            }
            TurnReply::Text(req.text.clone())
        }),
        |cfg| cfg.max_queued_turns = 2,
    );
    let (client, _) = connected(&rig, text_caps());
    let opening = dm("a", "first");
    let group = opening.conversation_id.clone();
    client.send_inbound(&opening).unwrap();
    gate.wait_reached(1);
    let stranger =
        |key: &str| client.send_inbound(&inbound("chat-dm", &group, "unknown", key, key));
    for key in ["s1", "s2"] {
        assert!(!stranger(key).unwrap().accepted);
    }
    assert!(stranger("s1").unwrap().duplicate);
    assert_eq!(stranger("s3"), Err(ClientError::Backpressure));
    let load = rig.host.intake_snapshot();
    assert!(load["since_ms"].is_null());
    let refused = load["refused_on"].clone();
    assert_eq!(refused["chat"]["count"], 0, "no turn was wanting");
    assert_eq!(load["refused"], 0);
    let full = &refused["chat"]["chats"][0];
    assert_eq!(full["chat"], load["turns"][0]["session"]);
    assert_eq!((&full["waiting"], &full["count"]), (&json!(2), &json!(1)));
    assert_eq!(full["started_ms"], load["turns"][0]["started_ms"]);
    let elsewhere = inbound("chat-dm", "elsewhere", "somebody", "e", "hello");
    client
        .send_inbound(&elsewhere)
        .expect("one chat's flood leaves other chats their room");
    wait_for("the other chat's turn to end", || {
        status(&rig, "chat:chat-dm:e") != Some(TurnStatus::Pending)
            && rig.host.intake_snapshot()["running"] == 1
    });
    let load = rig.host.intake_snapshot();
    assert_eq!(
        load["refused_on"], refused,
        "the first chat has no room yet"
    );
    assert!(
        client
            .send_inbound(&dm("b", "still here"))
            .unwrap()
            .accepted
    );
    gate.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rig.host.intake_snapshot()["refused"], 0);
    assert!(stranger("s3").is_ok(), "room comes back by itself");
    assert!(rig.host.wait_idle(T));
    client.shutdown();
}

/// The host's own events called `name`, in order.
pub(crate) fn host_events(rig: &Rig, name: &str) -> Vec<TelemetryEvent> {
    rig.sink
        .events()
        .into_iter()
        .filter(|e| e.component == "sense_host" && e.name == name)
        .collect()
}

pub(crate) fn counts(events: &[TelemetryEvent]) -> Vec<Value> {
    events.iter().map(|e| e.attrs["count"].clone()).collect()
}

pub(crate) fn status(rig: &Rig, key: &str) -> Option<TurnStatus> {
    rig.store.turn_attempt(key).unwrap().map(|t| t.status)
}

/// The snapshot with times zeroed: they come from the wall clock.
fn snapshot(rig: &Rig) -> Vec<ActiveTurn> {
    rig.host
        .active_turns_snapshot()
        .into_iter()
        .map(|t| {
            assert!(t.started_ms > 0, "a listed turn says when it started");
            assert!(t.still_ms < 60_000, "it is moving: {t:?}");
            ActiveTurn {
                started_ms: 0,
                still_ms: 0,
                since_progress_ms: 0,
                ..t
            }
        })
        .collect()
}

/// A snapshot entry as [`snapshot`] shows it.
fn turn(
    transport: &str,
    conversation_id: &str,
    session_id: &str,
    attempt: Option<u32>,
    queued_count: usize,
    steerable: bool,
) -> ActiveTurn {
    ActiveTurn {
        transport: transport.into(),
        conversation_id: conversation_id.into(),
        session_id: session_id.into(),
        attempt,
        started_ms: 0,
        still_ms: 0,
        since_progress_ms: 0,
        waits: false,
        recovery_reads: Vec::new(),
        queued_count,
        steerable,
    }
}

/// Looks options up (read-only, parked at the gate) and books one (consequential), recording
/// every call that ran.
struct TripTools {
    gate: Arc<Gate>,
    ran: Mutex<Vec<String>>,
}

impl ToolExecutor for TripTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("lookup", "find options", json!({"type": "object"})),
            ToolDescriptor::new("book", "book an option", json!({"type": "object"}))
                .with_effect(Effect::Consequential, false),
        ]
    }

    fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
        if call.name == "lookup" {
            self.gate.pass();
        }
        self.ran.lock().unwrap().push(call.name.clone());
        ToolOutcome::ok(format!("{} done", call.name))
    }
}

#[test]
fn a_follow_up_reaches_the_running_turn_before_its_next_step() {
    let gate = Arc::new(Gate::default());
    let tools = Arc::new(TripTools {
        gate: gate.clone(),
        ran: Mutex::default(),
    });
    // Step one looks options up and books one; step two answers with what the person said
    // last.
    let model = Arc::new(ScriptedModel::new(Box::new(|req, call| {
        Ok(if call == 0 {
            vec![
                ModelEvent::Block(ouro_core::ContentBlock::tool_use("t1", "lookup", json!({}))),
                ModelEvent::Block(ouro_core::ContentBlock::tool_use("t2", "book", json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            let heard = req.messages.last().map(Message::text).unwrap_or_default();
            vec![
                ModelEvent::TextDelta(format!("re-planned with: {heard}")),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        })
    })));
    let engine = Arc::new(MemorySink::default());
    let runner = Arc::new(CoreTurnRunner::new(
        "testagent",
        "outward",
        "m",
        model.clone(),
        tools.clone(),
        Arc::new(MemoryApprovalStore::default()),
        engine.clone(),
    ));
    let rig = rig_with(runner, |_| {});
    let (client, rec) = connected(&rig, text_caps());

    client
        .send_inbound(&dm("k1", "find a table for tonight and book it"))
        .unwrap();
    // The turn is in its first step: the lookup is running and the booking is next.
    gate.wait_reached(1);
    let mut follow_up = steering(dm("k2", "just compare prices, don't book"));
    follow_up.transport_meta["message_id"] = json!("m8");
    follow_up.transport_meta["reply_to"] = json!({"message_id": "m7", "text": "the 7pm slot"});
    client.send_inbound(&follow_up).unwrap();

    // Acknowledged means taken: the guidance is on the running turn, not queued behind it.
    assert_eq!(counts(&host_events(&rig, "turn_steered")), vec![json!(1)]);
    assert_eq!(model.call_count(), 1, "the turn is still on its first step");
    assert_eq!(
        snapshot(&rig),
        vec![turn("chat-dm", "c1", "chat-dm:c1", Some(1), 0, true)]
    );

    gate.release();
    assert!(rig.host.wait_idle(T));
    // The model saw the guidance, framed like the person's own message, in its next step;
    // the booking it had planned never ran.
    let heard = "[This message's reply_to is not the one this turn opened with (in turn_context). \
                 If both still wait on you, answer each with its own send_message to its own \
                 reply_to, and keep each topic out of the other.]\n\
                 [message m8, replying to a message: \"the 7pm slot\" (message m7), \
                 reply_to: {\"conversation_id\":\"c1\",\"in_reply_to\":\"m8\",\"sense\":\"chat\"}]\n\
                 just compare prices, don't book";
    assert_eq!(model.call_count(), 2);
    assert_eq!(rec.texts(), vec![format!("re-planned with: {heard}")]);
    assert_eq!(*tools.ran.lock().unwrap(), vec!["lookup".to_string()]);
    let engine_events = engine.names();
    assert!(engine_events.contains(&"turn_steered".to_string()));
    assert!(engine_events.contains(&"tool_calls_preempted".to_string()));
    // One turn answered both messages, and both are settled.
    assert_eq!(status(&rig, "chat:chat-dm:k1"), Some(TurnStatus::Completed));
    assert_eq!(status(&rig, "chat:chat-dm:k2"), Some(TurnStatus::Completed));
    assert!(rig.host.active_turns_snapshot().is_empty());
    client.shutdown();
}

/// The turn's own `reply_to` leads to where it opened, so a message that joins it from somewhere
/// else in the chat brings its own, and says that both want an answer.
#[test]
fn a_message_that_joins_a_turn_says_where_its_answer_goes() {
    for (opened, joins) in [
        (None, Some("t1")),
        (Some("t1"), None),
        (Some("t1"), Some("t2")),
        (None, None),
        (Some("t1"), Some("t1")),
    ] {
        let gate = Arc::new(Gate::default());
        let heard = Arc::new(Mutex::new(Vec::new()));
        let (g, h) = (gate.clone(), heard.clone());
        let rig = rig_with(
            Scripted::new(move |req, _| {
                g.pass();
                let to = req.reply_to.as_ref().and_then(|to| to.in_reply_to.clone());
                h.lock().unwrap().push((to, req.cancel.take_steering()));
                TurnReply::Text("Here you go.".into())
            }),
            |_| {},
        );
        let (client, rec) = connected(&rig, text_caps());
        let written = |key: &str, id: &str, thread: Option<&str>| {
            let mut p = steering(dm(key, "about this"));
            p.transport_meta["message_id"] = json!(id);
            if let Some(thread) = thread {
                p.transport_meta["reply_to"] = json!({"message_id": thread});
            }
            client.send_inbound(&p).unwrap();
        };
        written("k1", "m1", opened);
        gate.wait_reached(1);
        written("k2", "m2", joins);
        gate.release();
        assert!(rig.host.wait_idle(T));
        let heard = heard.lock().unwrap();
        let [(to, read)] = &heard[..] else {
            panic!("one turn expected: {heard:?}");
        };
        assert_eq!(to.as_deref(), opened.map(|_| "m1"));
        let mut address = json!({"sense": "chat", "conversation_id": "c1"});
        if joins.is_some() {
            address["in_reply_to"] = json!("m2");
        }
        assert_eq!(read.len(), 1, "{read:?}");
        let apart = opened != joins;
        let first = ["[message m2", "[This message's reply_to is not the one"][usize::from(apart)];
        assert!(read[0].starts_with(first), "{read:?}");
        assert!(read[0].contains("[message m2"), "{read:?}");
        let said = format!(", reply_to: {address}]\nabout this");
        assert!(read[0].ends_with(&said), "{read:?}");
        // Plain words go where the turn opened, as the agent is told.
        let sent: Vec<_> = (rec.outbound.lock().unwrap().iter())
            .map(|o| o.in_reply_to.clone())
            .collect();
        let under = opened.map(|_| "m1".to_string());
        assert_eq!(sent, [under], "{opened:?} {joins:?}");
        client.shutdown();
    }
}

/// After an approval the turn's own words go where the question was asked, so that is what a message
/// that joins it is held against, not where the yes was written.
#[test]
fn a_message_that_joins_an_approved_turn_is_held_against_where_the_question_was_asked() {
    for (asked_in, joins, apart) in [
        (Some("t1"), None, true),
        (Some("t1"), Some("t1"), false),
        (None, None, false),
        (None, Some("t1"), true),
    ] {
        let gate = Arc::new(Gate::default());
        let heard = Arc::new(Mutex::new(Vec::new()));
        let (g, h) = (gate.clone(), heard.clone());
        let runner = Scripted::with_resume(
            |_, _| {
                TurnReply::NeedsApproval(ApprovalPrompt {
                    checkpoint_id: "cp1".into(),
                    digest: "dig1".into(),
                    summary: "Run `deploy`".into(),
                    min_trust: Trust::Friend,
                    expires_at_ms: u64::MAX,
                })
            },
            move |_, cancel| {
                g.pass();
                *h.lock().unwrap() = cancel.take_steering();
                TurnReply::Text("Deployed.".into())
            },
        );
        let rig = rig_with(runner, |_| {});
        let (client, rec) = connected(&rig, text_caps());
        let written = |id: &str, text: &str, thread: Option<&str>| {
            let mut p = steering(dm(id, text));
            p.transport_meta["message_id"] = json!(id);
            if let Some(root) = thread {
                p.transport_meta["reply_to"] = json!({"message_id": root});
            }
            client.send_inbound(&p).unwrap();
        };
        written("m1", "deploy it", asked_in);
        assert!(rig.host.wait_idle(T));
        written("m2", "1", None);
        gate.wait_reached(1);
        written("m3", "and the docs?", joins);
        gate.release();
        assert!(rig.host.wait_idle(T));

        let heard = heard.lock().unwrap().join("\n");
        assert!(heard.contains("and the docs?"), "{heard}");
        let noted = heard.contains("[This message's reply_to is not the one");
        assert_eq!(noted, apart, "{asked_in:?} {joins:?}: {heard}");
        let sent = rec.outbound.lock().unwrap();
        let answer = sent.iter().find(|o| o.text == "Deployed.").unwrap();
        assert_eq!(answer.in_reply_to.as_deref(), asked_in.map(|_| "m1"));
        drop(sent);
        client.shutdown();
    }
}

/// A burst written in two places is answered in the main chat, so that is what a message that
/// joins its turn is held against.
#[test]
fn a_message_that_joins_a_burst_written_apart_is_held_against_the_main_chat() {
    let gate = Arc::new(Gate::default());
    let heard = Arc::new(Mutex::new(Vec::new()));
    let opened = Arc::new(Mutex::new(Vec::new()));
    let (g, h, o) = (gate.clone(), heard.clone(), opened.clone());
    let runner = Scripted::new(move |req, _| {
        o.lock().unwrap().push(req.text.clone());
        g.pass();
        *h.lock().unwrap() = req.cancel.take_steering();
        TurnReply::Silent
    });
    let clock = Arc::new(BurstClock::new());
    let rig = burst_rig(clock.clone(), runner);
    let (client, _rec) = connected(&rig, typing_caps());
    let written = |id: &str, thread: Option<&str>| {
        let mut p = dm(id, "hm");
        p.transport_meta = json!({"message_id": id});
        if let Some(root) = thread {
            p.transport_meta["reply_to"] = json!({"message_id": root});
        }
        client.send_inbound(&p).unwrap();
    };
    written("m1", Some("t1"));
    written("m2", None);
    clock.settle();
    gate.wait_reached(1);
    let first = opened.lock().unwrap()[0].clone();
    assert!(
        first.contains("[message m1") && first.contains("[message m2"),
        "{first}"
    );
    written("m3", Some("t1"));
    written("m4", None);
    gate.release();
    assert!(rig.host.wait_idle(T));
    let heard = heard.lock().unwrap();
    let noted: Vec<_> = (heard.iter())
        .map(|text| text.starts_with("[This message's reply_to is not the one"))
        .collect();
    assert_eq!(noted, [true, false], "{heard:?}");
    client.shutdown();
}

#[test]
fn a_plain_follow_up_steers_by_default_and_one_marked_queue_waits_its_turn() {
    let gate = Arc::new(Gate::default());
    let g = gate.clone();
    let log = Arc::new(Mutex::new(Vec::<(String, Vec<String>)>::new()));
    let l = log.clone();
    let rig = rig_with(
        Scripted::new(move |req, _| {
            if req.text == "can you check the flights" {
                g.pass();
            }
            // Stands in for the turn loop, which takes guidance before each step.
            let taken = req.cancel.take_steering();
            l.lock().unwrap().push((req.text.clone(), taken));
            TurnReply::Silent
        }),
        |_| {},
    );
    let (client, _rec) = connected(&rig, text_caps());

    client
        .send_inbound(&dm("f1", "can you check the flights"))
        .unwrap();
    gate.wait_reached(1);
    // A chat sense (Teams, iMessage, Telegram) sets no mode: the person's follow-up reaches
    // the turn already working on their last message.
    client
        .send_inbound(&dm("f2", "if we have access, anyway"))
        .unwrap();
    assert_eq!(counts(&host_events(&rig, "turn_steered")), vec![json!(1)]);
    // A sense that marks a message `queue` keeps it for a turn of its own.
    client
        .send_inbound(&queued(dm("f3", "then book the hotel")))
        .unwrap();
    assert_eq!(
        snapshot(&rig),
        vec![turn("chat-dm", "c1", "chat-dm:c1", Some(1), 1, true)]
    );

    gate.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            (
                "can you check the flights".to_string(),
                vec!["if we have access, anyway".to_string()]
            ),
            ("then book the hotel".to_string(), vec![]),
        ]
    );
    for key in ["f1", "f2", "f3"] {
        assert_eq!(
            status(&rig, &format!("chat:chat-dm:{key}")),
            Some(TurnStatus::Completed)
        );
    }
    client.shutdown();
}

#[test]
fn a_delayed_push_for_an_already_read_note_keeps_unseen_follow_ups_aligned() {
    let gate = Arc::new(Gate::default());
    let g = gate.clone();
    let rig = rig_with(
        Scripted::new(move |req, _| {
            if req.text == "first" {
                req.cancel.read_note("note:helper:1");
                g.pass();
                assert_eq!(req.cancel.steering_len(), 1);
            }
            TurnReply::Text(format!("echo: {}", req.text))
        }),
        |_| {},
    );
    let (client, rec) = connected(&rig, text_caps());
    client.send_inbound(&dm("k1", "first")).unwrap();
    gate.wait_reached(1);
    client
        .send_inbound(&steering(dm("k2", "still owed")))
        .unwrap();
    rig.host
        .steer_active_note(
            "chat-dm",
            "c1",
            "read from disk",
            Some("note:helper:1"),
            true,
        )
        .unwrap();
    gate.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), ["echo: first", "echo: still owed"]);
    assert_eq!(counts(&host_events(&rig, "turn_steered")), [json!(1)]);
    assert_eq!(counts(&host_events(&rig, "steer_requeued")), [json!(1)]);
    assert!(host_events(&rig, "steer_undelivered").is_empty());
    assert!(rig.host.take_alerts().is_empty());
    client.shutdown();
}

#[test]
fn a_follow_up_the_turn_never_saw_runs_next_as_its_own_turn() {
    let gate = Arc::new(Gate::default());
    let g = gate.clone();
    let tokens = Arc::new(Mutex::new(Vec::<CancelToken>::new()));
    let t = tokens.clone();
    let rig = rig_with(
        Scripted::new(move |req, _| {
            t.lock().unwrap().push(req.cancel.clone());
            if req.text == "first" {
                // The turn's last step ends here, so guidance that arrives now comes too late.
                g.pass();
            }
            TurnReply::Text(format!("echo: {}", req.text))
        }),
        |_| {},
    );
    let (client, rec) = connected(&rig, text_caps());

    client.send_inbound(&dm("k1", "first")).unwrap();
    gate.wait_reached(1);
    client
        .send_inbound(&steering(dm("k2", "and a second thing")))
        .unwrap();
    assert_eq!(counts(&host_events(&rig, "turn_steered")), vec![json!(1)]);
    gate.release();
    assert!(rig.host.wait_idle(T));

    assert_eq!(rec.texts(), vec!["echo: first", "echo: and a second thing"]);
    assert_eq!(counts(&host_events(&rig, "steer_requeued")), vec![json!(1)]);
    let tokens = tokens.lock().unwrap();
    assert_eq!(tokens.len(), 2);
    assert!(
        !tokens[0].has_steering(),
        "the host took back what the turn never saw"
    );
    assert!(!tokens[1].is_cancelled() && !tokens[1].has_steering());
    assert_eq!(status(&rig, "chat:chat-dm:k2"), Some(TurnStatus::Completed));
    assert!(rig.host.take_alerts().is_empty());
    client.shutdown();
}

/// Messages that waited out a restart join the turn ahead of them, and so does what comes next. One
/// whose turn had started, or that was sent while an approval card was open, keeps its own turn.
#[test]
fn messages_that_waited_out_a_restart_are_not_answered_one_turn_at_a_time() {
    let gate = Arc::new(Gate::default());
    let g = gate.clone();
    let rig = rig_with(
        Scripted::new(move |req, _| {
            if req.text == "one" {
                g.pass();
            }
            let joined = req.cancel.take_steering();
            TurnReply::Text(format!("{} + {joined:?}", req.text))
        }),
        |_| {},
    );
    let journal = |id: &str, text: &str, card: Value| {
        let key = format!("chat:chat-dm:{id}");
        let payload = json!({"sense_id": "chat", "key": key, "params": dm(id, text),
            "bound_approval": card});
        let event = ouro_arc::InboundEvent {
            transport: "chat-dm",
            idempotency_key: &key,
            payload: &payload,
        };
        rig.store.record_inbound(&event, 1).unwrap();
        key
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let mut keys = vec![
        journal("k1", "one", Value::Null),
        journal("k2", "two", Value::Null),
        journal("k3", "three", Value::Null),
    ];
    rig.store.begin_turn(&keys[0], 3, now).unwrap();

    let (client, rec) = connected(&rig, text_caps());
    gate.wait_reached(1);
    wait_for("both to join", || {
        snapshot(&rig).first().is_some_and(|t| t.queued_count == 0)
            && counts(&host_events(&rig, "turn_steered"))
                .iter()
                .filter_map(Value::as_u64)
                .sum::<u64>()
                == 2
    });
    client.send_inbound(&dm("k4", "four")).unwrap();
    keys.push("chat:chat-dm:k4".into());
    gate.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), [r#"one + ["two", "three", "four"]"#]);
    for key in &keys {
        assert_eq!(status(&rig, key), Some(TurnStatus::Completed), "{key}");
    }
    client.shutdown();

    let started = journal("k5", "five", Value::Null);
    let also_started = journal("k6", "six", Value::Null);
    for key in [&started, &also_started] {
        rig.store.begin_turn(key, 3, now).unwrap();
    }
    journal("k7", "yes", json!({"checkpoint_id": "cp", "digest": "d"}));
    let (client, rec) = connected(&rig, text_caps());
    wait_for("their own turns", || rec.texts().len() == 3);
    assert_eq!(rec.texts(), ["five + []", "six + []", "yes + []"]);
    client.shutdown();
}

/// It says when it was sent above its heading, and one another machine brought has no id there.
#[test]
fn a_threaded_message_that_waited_out_a_restart_says_its_answer_goes_elsewhere() {
    for meta in [
        json!({"message_id": "m2", "reply_to": {"message_id": "a1"}}),
        json!({"message_guid": "m2", "brought_by": "studio", "reply_to": {"message_id": "a1"}}),
    ] {
        let gate = Arc::new(Gate::default());
        let g = gate.clone();
        let rig = rig_with(
            Scripted::new(move |req, _| {
                g.pass();
                TurnReply::Text(req.cancel.take_steering().join("\n"))
            }),
            |_| {},
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let mut second = dm("k2", "two");
        (second.sent_at, second.transport_meta) = (now - 60_000, meta);
        for (id, params) in [("k1", dm("k1", "one")), ("k2", second)] {
            let key = format!("chat:chat-dm:{id}");
            let payload = json!({"sense_id": "chat", "key": key, "params": params,
                "bound_approval": null});
            let event = ouro_arc::InboundEvent {
                transport: "chat-dm",
                idempotency_key: &key,
                payload: &payload,
            };
            rig.store.record_inbound(&event, 1).unwrap();
        }
        let (client, rec) = connected(&rig, text_caps());
        gate.wait_reached(1);
        wait_for("it to join", || {
            counts(&host_events(&rig, "turn_steered")) == [json!(1)]
        });
        gate.release();
        assert!(rig.host.wait_idle(T));
        let texts = rec.texts();
        let start = "[This message's reply_to is not the one this turn opened with";
        assert!(texts[0].starts_with(start), "{texts:?}");
        assert!(texts[0].contains("\n[Sent "), "{texts:?}");
        client.shutdown();
    }
}

#[test]
fn barge_in_cancels_the_turn_and_its_mailbox_and_the_next_message_starts_fresh() {
    let gate = Arc::new(Gate::default());
    let g = gate.clone();
    let tokens = Arc::new(Mutex::new(Vec::<CancelToken>::new()));
    let t = tokens.clone();
    let rig = rig_with(
        Scripted::new(move |req, on_delta| {
            t.lock().unwrap().push(req.cancel.clone());
            if req.text != "book a table" {
                return TurnReply::Text(format!("fresh: {}", req.text));
            }
            on_delta("Let me ");
            g.pass();
            // The caller talked over this: none of it is shown.
            on_delta("check.");
            TurnReply::Text("Let me check.".into())
        }),
        |_| {},
    );
    let caps = Capabilities {
        streaming_edits: true,
        actions: vec!["response.cancel".into()],
        ..Capabilities::default()
    };
    let (client, rec) = connect(&rig.host, "voice", "tok-voice", caps);
    assert!(client.wait_connected(T));
    let said = |key: &str, text: &str| inbound("phone", "call-1", "+15550100", key, text);
    let talk_over = || BargeIn {
        transport: "phone".into(),
        call_id: "call-1".into(),
        message: None,
    };

    client.send_inbound(&said("v1", "book a table")).unwrap();
    gate.wait_reached(1);
    client
        .send_inbound(&steering(said("v2", "for four")))
        .unwrap();
    let running = tokens.lock().unwrap()[0].clone();
    assert!(running.has_steering());

    client.send_barge_in(&talk_over()).unwrap();
    wait_for("barge-in handled", || {
        !host_events(&rig, "turn_barged_in").is_empty()
    });
    // Both stop at once, while the turn's runner is still busy: it is cancelled, and the
    // guidance queued on it was taken back rather than delivered.
    assert_eq!(
        host_events(&rig, "turn_barged_in")[0].attrs["cancelled"],
        json!(true)
    );
    assert!(running.is_cancelled());
    assert!(!running.has_steering());
    wait_for("speech cancelled", || {
        rec.executed.lock().unwrap().len() == 1
    });
    assert_eq!(counts(&host_events(&rig, "steer_requeued")), vec![json!(1)]);
    assert_eq!(
        snapshot(&rig),
        vec![turn("phone", "call-1", "phone:call-1", Some(1), 1, false)]
    );
    assert_eq!(
        rig.host
            .steer_active_turn("phone", "call-1", "outside, please"),
        Err(SteerError::NotSteerable("phone:call-1".into()))
    );
    client.send_inbound(&said("v3", "actually, sushi")).unwrap();

    gate.release();
    assert!(rig.host.wait_idle(T));
    // The talked-over turn's stream closes empty; the follow-up and the next message each run
    // as a fresh turn of their own.
    let sent: Vec<(OutboundKind, String)> = rec
        .outbound
        .lock()
        .unwrap()
        .iter()
        .map(|o| (o.kind, o.text.clone()))
        .collect();
    assert_eq!(
        sent,
        vec![
            (OutboundKind::StreamStart, "Let me ".to_string()),
            (OutboundKind::StreamFinal, String::new()),
            (OutboundKind::Message, "fresh: for four".to_string()),
            (OutboundKind::Message, "fresh: actually, sushi".to_string()),
        ]
    );
    let tokens = tokens.lock().unwrap().clone();
    assert_eq!(tokens.len(), 3);
    for fresh in &tokens[1..] {
        assert!(!fresh.is_cancelled() && !fresh.has_steering());
    }
    for key in ["v1", "v2", "v3"] {
        assert_eq!(
            status(&rig, &format!("voice:phone:{key}")),
            Some(TurnStatus::Completed)
        );
    }
    assert!(rig.host.active_turns_snapshot().is_empty());

    // Talking over an agent that is not answering still stops its speech, and cancels nothing.
    client.send_barge_in(&talk_over()).unwrap();
    wait_for("idle barge-in handled", || {
        host_events(&rig, "turn_barged_in").len() == 2
    });
    assert_eq!(
        host_events(&rig, "turn_barged_in")[1].attrs["cancelled"],
        json!(false)
    );
    wait_for("speech cancelled again", || {
        rec.executed.lock().unwrap().len() == 2
    });
    client.shutdown();
}

/// Its first `deaths` attempts die. The host waits at the gate between each and the next.
struct Dies {
    deaths: usize,
    between: Arc<Gate>,
    /// What each turn was told, and whether it was cancelled from the start.
    ran: Mutex<Vec<(String, bool)>>,
}

impl TurnRunner for Dies {
    fn run(&self, req: &TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
        let dies = {
            let mut ran = self.ran.lock().unwrap();
            ran.push((req.text.clone(), req.cancel.is_cancelled()));
            ran.len() <= self.deaths
        };
        if dies {
            std::thread::sleep(T);
        }
        TurnReply::Text(format!("fresh: {}", req.text))
    }

    fn resume(&self, _: &str, _: &ApprovalDecision, _: &CancelToken) -> TurnReply {
        TurnReply::Silent
    }

    fn abandon(&self, _: &str) {
        self.between.pass();
    }
}

/// It goes on before the chat that was already waiting for its place, it can still be talked over,
/// and it is let go of once.
#[test]
fn a_dead_turn_goes_on_before_the_chats_that_wait() {
    for talked_over in [false, true] {
        let gate = Arc::new(Gate::default());
        let runner = Arc::new(Dies {
            deaths: 1,
            between: gate.clone(),
            ran: Mutex::default(),
        });
        let rig = rig_with(runner.clone(), |config| {
            config.max_queued_turns = 1;
            // As in the test below: the time a healthy turn may stand still on a busy machine.
            config.ready_stall_ms = 10_000;
        });
        let (client, rec) = connected(&rig, text_caps());
        let send = |chat: &str, from: &str, key: &str, text: &str| {
            let message = inbound("chat-dm", chat, from, key, text);
            client.send_inbound(&message).unwrap();
        };
        send("c1", "alice-ext", "a", "book a table");
        wait_for("the first turn", || runner.ran.lock().unwrap().len() == 1);
        send("c2", "bob-ext", "b", "another chat");
        gate.wait_reached(1);
        assert_eq!(rig.host.intake_snapshot()["waiting"], 1);
        if talked_over {
            client
                .send_barge_in(&BargeIn {
                    transport: "chat-dm".into(),
                    call_id: "c1".into(),
                    message: None,
                })
                .unwrap();
            wait_for("barge-in handled", || {
                !host_events(&rig, "turn_barged_in").is_empty()
            });
        }
        gate.release();
        assert!(rig.host.wait_idle(T));
        assert_eq!(
            *runner.ran.lock().unwrap(),
            [
                ("book a table".to_string(), false),
                ("book a table".to_string(), talked_over),
                ("another chat".to_string(), false),
            ]
        );
        let c1 = (!talked_over).then_some("fresh: book a table");
        let said: Vec<_> = c1.into_iter().chain(["fresh: another chat"]).collect();
        assert_eq!(rec.texts(), said);
        assert_eq!(rig.host.idle_counts(), (0, 0), "each is let go of once");
        client.shutdown();
    }
}

#[test]
fn a_turn_talked_over_between_dying_and_going_on_says_nothing() {
    talked_over_after(1);
}

#[test]
fn a_turn_talked_over_as_it_dies_again_says_nothing_later() {
    talked_over_after(2);
}

/// Talks over a turn between its last of `deaths` and what comes next.
fn talked_over_after(deaths: usize) {
    let gate = Arc::new(Gate::default());
    let runner = Arc::new(Dies {
        deaths,
        between: gate.clone(),
        ran: Mutex::default(),
    });
    // 10 s: Claude 12-29, ouroboros#5098. Healthy turns stood still for up to 6 s on a busy Windows
    // machine; measured.
    let rig = rig_with(runner.clone(), |config| {
        // Its runner asks no model, so to the host its turns are always getting ready.
        config.ready_stall_ms = 10_000;
    });
    let (client, rec) = connect(&rig.host, "voice", "tok-voice", Capabilities::default());
    assert!(client.wait_connected(T));
    let said = |key: &str, text: &str| inbound("phone", "call-1", "+15550100", key, text);
    client.send_inbound(&said("v1", "book a table")).unwrap();
    for _ in 1..deaths {
        gate.release();
    }
    gate.wait_reached(deaths);
    client.send_inbound(&said("v2", "actually, sushi")).unwrap();
    client
        .send_barge_in(&BargeIn {
            transport: "phone".into(),
            call_id: "call-1".into(),
            message: None,
        })
        .unwrap();
    wait_for("barge-in handled", || {
        !host_events(&rig, "turn_barged_in").is_empty()
    });
    gate.release();
    assert!(rig.host.wait_idle(T));
    let mut ran = vec![("book a table".to_string(), false); deaths];
    ran.push(("book a table".to_string(), true));
    ran.push(("actually, sushi".to_string(), false));
    assert_eq!(*runner.ran.lock().unwrap(), ran);
    assert_eq!(rec.texts(), ["fresh: actually, sushi"]);
    client.shutdown();
}

#[test]
fn the_snapshot_shows_each_conversations_turn_and_queue_and_empties_when_done() {
    let (c1, c2) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let (g1, g2) = (c1.clone(), c2.clone());
    let rig = rig_with(
        Scripted::new(move |req, _| {
            match req.text.as_str() {
                "one" => g1.pass(),
                "hi" => g2.pass(),
                _ => {}
            }
            TurnReply::Text(format!("echo: {}", req.text))
        }),
        |_| {},
    );
    let (client, rec) = connected(&rig, text_caps());
    assert!(rig.host.active_turns_snapshot().is_empty());

    client.send_inbound(&dm("a1", "one")).unwrap();
    c1.wait_reached(1);
    client.send_inbound(&queued(dm("a2", "two"))).unwrap();
    client.send_inbound(&queued(dm("a3", "three"))).unwrap();
    let mut threaded = inbound("chat-dm", "c2", "bob-ext", "b1", "hi");
    threaded.thread_id = Some("t9".into());
    client.send_inbound(&threaded).unwrap();
    c2.wait_reached(1);

    assert_eq!(
        snapshot(&rig),
        vec![
            turn("chat-dm", "c1", "chat-dm:c1", Some(1), 2, true),
            turn("chat-dm", "c2", "chat-dm:c2#t9", Some(1), 0, true),
        ]
    );
    let shown = serde_json::to_value(&rig.host.active_turns_snapshot()[0]).unwrap();
    for field in [
        "transport",
        "conversation_id",
        "session_id",
        "attempt",
        "started_ms",
        "still_ms",
        "since_progress_ms",
        "waits",
        "queued_count",
        "steerable",
    ] {
        assert!(shown.get(field).is_some(), "status surfaces show `{field}`");
    }

    c1.release();
    wait_for("the first conversation drained", || {
        rig.host.active_turns_snapshot().len() == 1
    });
    assert_eq!(
        snapshot(&rig),
        vec![turn("chat-dm", "c2", "chat-dm:c2#t9", Some(1), 0, true)]
    );
    c2.release();
    assert!(rig.host.wait_idle(T));
    assert!(rig.host.active_turns_snapshot().is_empty());
    assert_eq!(rec.texts().len(), 4);
    client.shutdown();
}

#[test]
fn only_the_same_person_in_the_same_session_steers_and_never_out_of_order() {
    let gate = Arc::new(Gate::default());
    let g = gate.clone();
    let log = Arc::new(Mutex::new(Vec::<(String, Vec<String>)>::new()));
    let l = log.clone();
    let rig = rig_with(
        Scripted::new(move |req, _| {
            if req.text == "start" {
                g.pass();
            }
            // Stands in for the turn loop, which takes guidance before each step.
            let taken = req.cancel.take_steering();
            l.lock().unwrap().push((req.text.clone(), taken));
            TurnReply::Silent
        }),
        |_| {},
    );
    let (client, _rec) = connected(&rig, text_caps());

    client.send_inbound(&dm("e1", "start")).unwrap();
    gate.wait_reached(1);
    // Someone else in the conversation does not steer alice's turn.
    let bob = inbound("chat-dm", "c1", "bob-ext", "e2", "bob chimes in");
    client.send_inbound(&steering(bob)).unwrap();
    // Nor does alice from another thread: that is another session.
    let mut aside = steering(dm("e3", "thread aside"));
    aside.thread_id = Some("t2".into());
    client.send_inbound(&aside).unwrap();
    // Her follow-up in the same session does, with no mode set.
    client.send_inbound(&dm("e4", "also check prices")).unwrap();
    // A message marked to queue waits its turn, and her follow-up to it steers the turn that
    // answers it, not this one.
    client
        .send_inbound(&queued(dm("e5", "new question")))
        .unwrap();
    client
        .send_inbound(&steering(dm("e6", "about the new question")))
        .unwrap();
    assert_eq!(
        snapshot(&rig),
        vec![turn("chat-dm", "c1", "chat-dm:c1", Some(1), 4, true)]
    );

    gate.release();
    assert!(rig.host.wait_idle(T));
    let strings = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            ("start".to_string(), strings(&["also check prices"])),
            ("bob chimes in".to_string(), vec![]),
            ("thread aside".to_string(), vec![]),
            (
                "new question".to_string(),
                strings(&["about the new question"])
            ),
        ]
    );
    // One taken on arrival, one when the turn it follows up started.
    assert_eq!(
        counts(&host_events(&rig, "turn_steered")),
        vec![json!(1), json!(1)]
    );
    for key in ["e1", "e2", "e3", "e4", "e5", "e6"] {
        assert_eq!(
            status(&rig, &format!("chat:chat-dm:{key}")),
            Some(TurnStatus::Completed)
        );
    }
    client.shutdown();
}

#[test]
fn a_host_caller_steers_the_running_turn_and_hears_when_it_cannot() {
    let gate = Arc::new(Gate::default());
    let g = gate.clone();
    let taken = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let t = taken.clone();
    let rig = rig_with(
        Scripted::new(move |req, _| {
            g.pass();
            // "wrap up" ends after its last step, before late guidance would be taken.
            if req.text != "wrap up" {
                t.lock().unwrap().push(req.cancel.take_steering());
            }
            TurnReply::Text(format!("echo: {}", req.text))
        }),
        |_| {},
    );
    let (client, rec) = connected(&rig, text_caps());

    let idle = rig
        .host
        .steer_active_turn("chat-dm", "c1", "prefer trains")
        .unwrap_err();
    assert_eq!(idle, SteerError::NotSteerable("chat-dm:c1".into()));
    assert!(idle.to_string().contains("send it as a message instead"));

    client.send_inbound(&dm("h1", "plan a trip")).unwrap();
    gate.wait_reached(1);
    assert_eq!(
        rig.host.steer_active_turn("chat-dm", "c1", "  "),
        Err(SteerError::Blank)
    );
    assert_eq!(
        rig.host.steer_active_turn("chat-dm", "c1", "prefer trains"),
        Ok(SteerReceipt {
            session_id: "chat-dm:c1".into()
        })
    );
    let steered = host_events(&rig, "turn_steered");
    assert_eq!(steered.len(), 1);
    assert_eq!(steered[0].attrs["source"], json!("host"));
    gate.release();

    // Guidance that comes in after a turn's last step is reported, never run as a turn.
    client.send_inbound(&queued(dm("h2", "wrap up"))).unwrap();
    gate.wait_reached(2);
    rig.host
        .steer_active_turn("chat-dm", "c1", "one more thing")
        .unwrap();
    gate.release();
    assert!(rig.host.wait_idle(T));

    assert_eq!(
        *taken.lock().unwrap(),
        vec![vec!["prefer trains".to_string()]]
    );
    assert_eq!(rec.texts(), vec!["echo: plan a trip", "echo: wrap up"]);
    assert_eq!(
        counts(&host_events(&rig, "steer_undelivered")),
        vec![json!(1)]
    );
    assert!(host_events(&rig, "steer_requeued").is_empty());
    let alerts = rig.host.take_alerts();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].kind, "steer_undelivered");
    assert_eq!(alerts[0].key, "chat:chat-dm:h2");
    client.shutdown();
}

#[test]
fn an_approval_answer_never_steers_and_a_resumed_turn_can_be_steered_and_talked_over() {
    let gate = Arc::new(Gate::default());
    let (g1, g2) = (gate.clone(), gate.clone());
    let resumed = Arc::new(Mutex::new(Vec::<CancelToken>::new()));
    let r = resumed.clone();
    let rig = rig_with(
        Scripted::with_resume(
            move |req, _| {
                if req.text == "deploy it" {
                    return TurnReply::NeedsApproval(ApprovalPrompt {
                        checkpoint_id: "cp1".into(),
                        digest: "dig1".into(),
                        summary: "Run `deploy`".into(),
                        min_trust: Trust::Friend,
                        expires_at_ms: u64::MAX,
                    });
                }
                if req.text == "status?" {
                    g1.pass();
                }
                TurnReply::Text(format!("re: {}", req.text))
            },
            move |d, cancel| {
                r.lock().unwrap().push(cancel.clone());
                g2.pass();
                TurnReply::Text(format!("approved={}", d.approved))
            },
        ),
        |_| {},
    );
    let (client, rec) = connected(&rig, text_caps());

    client.send_inbound(&dm("g1", "deploy it")).unwrap();
    wait_for("approval card", || rec.texts().len() == 1);
    assert!(rig.host.wait_idle(T));
    // While another turn runs, a "1" that asks to steer still answers the card: it waits.
    client.send_inbound(&dm("g2", "status?")).unwrap();
    gate.wait_reached(1);
    client.send_inbound(&steering(dm("g3", "1"))).unwrap();
    assert!(host_events(&rig, "turn_steered").is_empty());
    assert_eq!(
        snapshot(&rig),
        vec![turn("chat-dm", "c1", "chat-dm:c1", Some(1), 1, true)]
    );
    gate.release();

    // The approved turn resumes like any other turn: guidance reaches it and a barge-in stops it.
    gate.wait_reached(2);
    client
        .send_inbound(&steering(dm("g4", "make it quick")))
        .unwrap();
    let token = resumed.lock().unwrap()[0].clone();
    assert!(token.has_steering());
    client
        .send_barge_in(&BargeIn {
            transport: "chat-dm".into(),
            call_id: "c1".into(),
            message: None,
        })
        .unwrap();
    wait_for("barge-in handled", || {
        !host_events(&rig, "turn_barged_in").is_empty()
    });
    assert!(token.is_cancelled());
    gate.release();
    assert!(rig.host.wait_idle(T));

    // The talked-over answer is dropped; the guidance it never saw ran as its own turn.
    assert_eq!(rec.texts()[1..], ["re: status?", "re: make it quick"]);
    for key in ["g1", "g2", "g3", "g4"] {
        assert_eq!(
            status(&rig, &format!("chat:chat-dm:{key}")),
            Some(TurnStatus::Completed)
        );
    }
    client.shutdown();
}

/// The turn that follows a resumed one that failed got ready at once, however long that one worked.
#[test]
fn what_a_failed_resume_took_is_not_counted_as_getting_the_next_turn_ready() {
    let taken = Arc::new(Mutex::new(Vec::new()));
    let seen = taken.clone();
    let runner = Scripted::with_resume(
        move |req, _| {
            seen.lock().unwrap().push(req.cancel.taken_at().is_some());
            if req.text != "deploy it" {
                return TurnReply::Text("It didn't work.".into());
            }
            TurnReply::NeedsApproval(ApprovalPrompt {
                checkpoint_id: "cp1".into(),
                digest: "dig1".into(),
                summary: "Run `deploy`".into(),
                min_trust: Trust::Friend,
                expires_at_ms: u64::MAX,
            })
        },
        |_, _| TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: "it broke".into(),
        },
    );
    let rig = rig_with(runner, |_| {});
    let (client, rec) = connected(&rig, text_caps());
    client.send_inbound(&dm("ask", "deploy it")).unwrap();
    assert!(rig.host.wait_idle(T));
    client.send_inbound(&dm("decision", "1")).unwrap();
    wait_for("the turn after it", || {
        rec.texts().iter().any(|text| text == "It didn't work.")
    });
    assert_eq!(*taken.lock().unwrap(), [true, false]);
    client.shutdown();
}

#[test]
fn an_unconfirmed_approval_refusal_returns_only_unanswered_follow_ups() {
    for (wrote, barged) in [(false, false), (false, true), (true, false), (true, true)] {
        let gate = Arc::new(Gate::default());
        let g = gate.clone();
        let runner = Scripted::with_resume(
            |req, _| {
                if req.text == "deploy it" {
                    return TurnReply::NeedsApproval(ApprovalPrompt {
                        checkpoint_id: "cp1".into(),
                        digest: "dig1".into(),
                        summary: "Run `deploy`".into(),
                        min_trust: Trust::Friend,
                        expires_at_ms: u64::MAX,
                    });
                }
                TurnReply::Text(format!("re: {}", req.text))
            },
            move |_, cancel| {
                g.pass();
                if wrote {
                    assert_eq!(cancel.take_steering(), ["first question"]);
                    g.pass();
                }
                assert_eq!(cancel.take_steering(), ["another question", "and one more"]);
                g.pass();
                TurnReply::RefusalUnconfirmed
            },
        );
        let rig = rig_with(runner, |_| {});
        let (client, rec) = connected(&rig, text_caps());
        client.send_inbound(&dm("ask", "deploy it")).unwrap();
        assert!(rig.host.wait_idle(T));
        assert_eq!(rec.texts().len(), 1);
        client.send_inbound(&dm("decision", "1")).unwrap();
        gate.wait_reached(1);
        if wrote {
            client.send_inbound(&dm("first", "first question")).unwrap();
            gate.release();
            gate.wait_reached(2);
            rig.host
                .send_proactive("chat", "c1", "first answer", "tool:send_message:first")
                .unwrap();
            rig.host.turn_wrote("chat-dm:c1");
        }
        client
            .send_inbound(&dm("extra", "another question"))
            .unwrap();
        client.send_inbound(&dm("last", "and one more")).unwrap();
        gate.release();
        gate.wait_reached(if wrote { 3 } else { 2 });
        let answer = "chat:chat-dm:decision";
        let returned = ["chat:chat-dm:extra", "chat:chat-dm:last"];
        rig.host.turn_saved(answer);
        for key in returned {
            assert_eq!(rig.store.joined_turn(key).unwrap().as_deref(), Some(answer));
        }
        if barged {
            client
                .send_barge_in(&BargeIn {
                    transport: "chat-dm".into(),
                    call_id: "c1".into(),
                    message: None,
                })
                .unwrap();
            wait_for("mailbox closed", || {
                host_events(&rig, "turn_barged_in")
                    .iter()
                    .any(|e| e.attrs["cancelled"] == true)
            });
        }
        gate.release();
        assert!(rig.host.wait_idle(T));

        let replies = rec.texts();
        if wrote {
            let first = rig
                .store
                .turn_attempt("chat:chat-dm:first")
                .unwrap()
                .unwrap();
            assert_eq!((first.status, first.attempts), (TurnStatus::Completed, 0));
            assert_eq!(replies[1], "first answer");
        }
        assert_eq!(
            replies[1 + usize::from(wrote)..],
            ["re: another question", "re: and one more"]
        );
        for key in returned {
            let turn = rig.store.turn_attempt(key).unwrap().unwrap();
            assert_eq!((turn.status, turn.attempts), (TurnStatus::Completed, 1));
            assert_eq!(rig.store.joined_turn(key).unwrap(), None);
            assert!(!rig.store.turn_refused(key).unwrap());
        }
        let decision = rig.store.turn_attempt(answer).unwrap().unwrap();
        assert_eq!(
            (decision.status, decision.attempts),
            (TurnStatus::Completed, 1)
        );
        assert!(!rig.store.turn_refused(answer).unwrap());
        assert!(host_events(&rig, "recovery_turn").is_empty());
        assert!(
            rig.store
                .side_effect_payload(&format!("decisions:refusal_stop:{answer}"))
                .unwrap()
                .is_some()
        );
        assert!(rig.store.list_scheduled_tasks().unwrap().is_empty());
        client.shutdown();
    }
}

/// Its own session has what was answered there, so that isn't repeated.
#[test]
fn a_turn_that_carries_out_a_yes_is_shown_what_it_never_read() {
    for (thread, answered, tells) in [(None, false, 1), (None, true, 0), (Some("t2"), true, 1)] {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let seen = shown.clone();
        let runner = Scripted::with_resume(
            move |req, _| match req.text.as_str() {
                text if text.contains("deploy it") => TurnReply::NeedsApproval(ApprovalPrompt {
                    checkpoint_id: "cp1".into(),
                    digest: "dig1".into(),
                    summary: "Run `deploy`".into(),
                    min_trust: Trust::Friend,
                    expires_at_ms: u64::MAX,
                }),
                _ if answered => TurnReply::Text("noted".into()),
                _ => TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: "it can't be read".into(),
                },
            },
            move |_, cancel| {
                seen.lock().unwrap().push(cancel.take_steering().join("\n"));
                TurnReply::Text("done".into())
            },
        );
        let rig = rig_with(runner, |_| {});
        let (client, _) = connected(&rig, text_caps());
        let says = |key: &str, text: &str, thread: Option<&str>| {
            let mut p = inbound("chat-dm", "room", "alice-ext", key, text);
            p.thread_id = thread.map(str::to_owned);
            client.send_inbound(&p).unwrap();
            assert!(rig.host.wait_idle(T));
        };
        says("ask", "deploy it", None);
        says("terms", "on these terms", thread);
        says("yes", "1", None);
        let shown = shown.lock().unwrap();
        let [shown] = &shown[..] else {
            panic!("{shown:?}");
        };
        assert_eq!(shown.matches("on these terms").count(), tells, "{shown}");
    }
}

/// An approval is carried out by a turn that knows what else was written: what an outage kept from
/// being answered, given up or not, and what somebody else in the group writes while it is decided.
#[test]
fn a_turn_that_carries_out_a_yes_is_told_what_still_waits_to_be_answered() {
    let down = Arc::new(AtomicBool::new(true));
    let gate = Arc::new(Gate::default());
    let told = Arc::new(Mutex::new(Vec::new()));
    let (out, g, heard) = (down.clone(), gate.clone(), told.clone());
    let runner = Scripted::with_resume(
        move |req, _| match req.text.as_str() {
            text if text.contains("deploy it") => TurnReply::NeedsApproval(ApprovalPrompt {
                checkpoint_id: "cp1".into(),
                digest: "dig1".into(),
                summary: "Run `deploy`".into(),
                min_trust: Trust::Friend,
                expires_at_ms: u64::MAX,
            }),
            text if out.load(Ordering::SeqCst) => {
                let away = !text.contains("not on a Friday");
                TurnReply::Failed {
                    retryable: away,
                    outage: away,
                    detail: "the model is away".into(),
                }
            }
            text => TurnReply::Text(format!("re: {text}")),
        },
        move |_, cancel| {
            heard.lock().unwrap().push(cancel.take_steering());
            g.pass();
            heard.lock().unwrap().push(cancel.take_steering());
            TurnReply::Text("done".into())
        },
    );
    let rig = rig_with(runner, |_| {});
    let (client, rec) = connected(&rig, text_caps());
    let group = |who: &str, key: &str, text: &str| {
        let mut p = inbound("chat-dm", "room", who, key, text);
        p.transport_meta = json!({"is_group": true, "admitted": true});
        client.send_inbound(&p).unwrap();
    };
    group("alice-ext", "ask", "deploy it");
    assert!(rig.host.wait_idle(T));
    group("alice-ext", "terms", "only to the test site");
    assert!(rig.host.wait_idle(T));
    group("alice-ext", "given-up", "and only after six");
    assert!(rig.host.wait_idle(T));
    let given_up = rig.store.fail_turn("chat:chat-dm:given-up", "away", 0);
    assert_eq!(given_up.unwrap(), TurnStatus::Abandoned);
    // A failure that no later try would mend, as is the turn that was to make up for it.
    group("alice-ext", "settled", "and not on a Friday");
    assert!(rig.host.wait_idle(T));
    let settled = rig.store.turn_attempt("chat:chat-dm:settled").unwrap();
    assert_eq!(settled.unwrap().status, TurnStatus::Completed);
    group("alice-ext", "yes", "1");
    gate.wait_reached(1);
    group("bob-ext", "no", "it broke there last time");
    wait_for("Bob's text to come in", || {
        let kept = rig.store.turn_attempt("chat:chat-dm:no");
        kept.unwrap().is_some()
    });
    down.store(false, Ordering::SeqCst);
    gate.release();
    assert!(rig.host.wait_idle(T));

    let told = told.lock().unwrap();
    let [before, during] = &told[..] else {
        panic!("{told:?}");
    };
    assert_eq!((before.len(), during.len()), (3, 1), "{told:?}");
    assert!(before[0].contains("only to the test site"), "{told:?}");
    assert!(before[1].contains("only after six"), "{told:?}");
    assert!(before[2].contains("not on a Friday"), "{told:?}");
    assert!(during[0].contains("it broke there last time"), "{told:?}");
    // Each still gets a turn of its own.
    let texts = rec.texts().join("\n");
    assert!(texts.contains("it broke there last time"), "{texts}");
    let terms = rig.store.turn_attempt("chat:chat-dm:terms").unwrap();
    assert_eq!(terms.unwrap().status, TurnStatus::Pending);
    client.shutdown();
}

#[test]
fn a_message_taken_in_by_a_turn_that_asks_for_approval_gets_its_own_answer() {
    let gate = Arc::new(Gate::default());
    let g = gate.clone();
    let runner = FnRunner::new(move |req, _| {
        if req.text != "deploy it" {
            return TurnReply::Text(format!("re: {}", req.text));
        }
        g.pass();
        assert_eq!(req.cancel.take_steering().len(), 2);
        TurnReply::NeedsApproval(ApprovalPrompt {
            checkpoint_id: "cp1".into(),
            digest: "dig1".into(),
            summary: "Run `deploy`".into(),
            min_trust: Trust::Friend,
            expires_at_ms: u64::MAX,
        })
    });
    let rig = rig_with(runner, |_| {});
    let (client, rec) = connected(&rig, text_caps());
    client.send_inbound(&dm("p1", "deploy it")).unwrap();
    gate.wait_reached(1);
    for (id, text) in [("p2", "what's the time?"), ("p3", "and the weather?")] {
        client.send_inbound(&steering(dm(id, text))).unwrap();
    }
    gate.release();
    assert!(rig.host.wait_idle(T));

    // Nobody has decided the card, and both have their answer, in order.
    assert_eq!(
        rec.texts()[1..],
        ["re: what's the time?", "re: and the weather?"]
    );
    for key in ["p2", "p3"] {
        let key = format!("chat:chat-dm:{key}");
        assert_eq!(status(&rig, &key), Some(TurnStatus::Completed));
        assert_eq!(rig.host.store().joined_turn(&key).unwrap(), None);
    }
    client.shutdown();
}

#[test]
fn only_words_and_files_a_sense_lets_steer_can_steer() {
    let words = |text: &str| steer::guidance(&steering(dm("u", text)));
    assert_eq!(words("also check prices"), Some("also check prices".into()));

    // With no mode a message steers too; marked to queue, or with any other mode, it waits
    // its turn.
    assert_eq!(
        steer::guidance(&dm("u", "also check prices")),
        Some("also check prices".into())
    );
    assert_eq!(QUEUE_MODE, "queue");
    assert_eq!(steer::guidance(&queued(dm("u", "also check prices"))), None);
    let mut other = dm("u", "also check prices");
    other.transport_meta = json!({"mode": "batch"});
    assert_eq!(steer::guidance(&other), None);
    let mut null = dm("u", "also check prices");
    null.transport_meta = json!({"mode": null});
    assert_eq!(steer::guidance(&null), Some("also check prices".into()));

    // Several text blocks read as lines.
    let mut lines = steering(dm("u", "first"));
    lines.content_blocks.push(ContentBlock::Text {
        text: "second".into(),
    });
    assert_eq!(steer::guidance(&lines), Some("first\nsecond".into()));

    // Blank words, control phrases, reactions and approval answers never steer.
    assert_eq!(words("  "), None);
    assert_eq!(words("/pause"), None);
    let mut reaction = steering(dm("u", "nice"));
    reaction.content_blocks.push(ContentBlock::Reaction {
        target_external_id: "m1".into(),
        name: "thumbsup".into(),
    });
    assert_eq!(steer::guidance(&reaction), None);
    let mut answer = steering(dm("u", ""));
    answer.content_blocks = vec![ContentBlock::ApprovalAnswer {
        request_id: "cp1".into(),
        digest: "dig1".into(),
        decision: Decision::Granted,
    }];
    assert_eq!(steer::guidance(&answer), None);
    let mut photo = steering(dm("u", "this one"));
    photo.attachments.push(AttachmentRef {
        handle: "h1".into(),
        mime: "image/png".into(),
        bytes: 10,
        name: None,
        path: None,
    });
    assert_eq!(steer::guidance(&photo), Some("this one".into()));
    photo.content_blocks.clear();
    assert_eq!(steer::guidance(&photo), Some(String::new()));
    let mut lost = steering(dm("u", ""));
    lost.transport_meta["attachment_errors"] = json!([]);
    assert_eq!(steer::guidance(&lost), None);
    lost.transport_meta["attachment_errors"] = json!([{"name": "a.heic"}]);
    assert_eq!(steer::guidance(&lost), Some(String::new()));
}

/// Hears "call me back" in any file, once the test lets it.
#[derive(Default)]
struct SlowEar(Gate);

impl std::fmt::Debug for SlowEar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SlowEar")
    }
}

impl ouro_sense_host::transcribe::Transcriber for SlowEar {
    fn transcribe(&self, _: &std::path::Path) -> Result<String, String> {
        self.0.pass();
        Ok("call me back".into())
    }
}

/// Each turn's words, then the guidance it took: its words, and how many pictures came along.
type Turns = Arc<Mutex<Vec<(String, Vec<(String, usize)>)>>>;

/// A rig whose turns wait at the gate, and whose transcriber waits for the test.
fn files_rig() -> (Rig, Arc<Gate>, Arc<SlowEar>, Turns) {
    let (gate, ear, turns) = (
        Arc::new(Gate::default()),
        Arc::new(SlowEar::default()),
        Turns::default(),
    );
    let (g, t, transcriber) = (gate.clone(), turns.clone(), ear.clone());
    let runner = Scripted::new(move |req, _| {
        g.pass();
        let taken = req.cancel.take_guidance().into_iter();
        let taken = taken.map(|(words, pictures)| (words, pictures.len()));
        t.lock().unwrap().push((req.text.clone(), taken.collect()));
        TurnReply::Text("ok".into())
    });
    let rig = rig_with(runner, |c| c.media.transcriber = Some(transcriber));
    (rig, gate, ear, turns)
}

/// `p` with a file of `bytes` its sense staged.
fn with_file(
    rig: &Rig,
    mut p: InboundParams,
    name: &str,
    mime: &str,
    bytes: &[u8],
) -> InboundParams {
    let path = rig.dir.path().join("staging").join(name);
    std::fs::write(&path, bytes).unwrap();
    p.attachments.push(AttachmentRef {
        handle: format!("attachment:chat-dm:{name}"),
        mime: mime.into(),
        bytes: bytes.len() as u64,
        name: Some(name.into()),
        path: Some(path.to_string_lossy().into()),
    });
    p
}

pub(crate) fn photo(rig: &Rig, key: &str, words: &str) -> InboundParams {
    let png = b"\x89PNG\r\n\x1a\npixels";
    with_file(rig, dm(key, words), &format!("{key}.png"), "image/png", png)
}

fn voice_note(rig: &Rig, key: &str) -> InboundParams {
    let mut p = dm(key, "");
    p.content_blocks.clear();
    let m4a = b"\x00\x00\x00\x1cftypM4A ";
    with_file(rig, p, &format!("{key}.m4a"), "audio/mp4", m4a)
}

fn steered(rig: &Rig) -> u64 {
    let events = counts(&host_events(rig, "turn_steered"));
    events.iter().filter_map(Value::as_u64).sum()
}

#[test]
fn files_join_the_running_turn_with_their_content_and_the_text_after_them() {
    let (rig, gate, ear, turns) = files_rig();
    let (client, _rec) = connected(&rig, text_caps());
    client.send_inbound(&dm("t1", "plan my evening")).unwrap();
    gate.wait_reached(1);

    // A photo and the text after it join at once; the same photo delivered again changes nothing.
    let menu = photo(&rig, "p1", "this menu");
    client.send_inbound(&menu).unwrap();
    client.send_inbound(&dm("t2", "any good?")).unwrap();
    wait_for("the photo and its text", || steered(&rig) == 2);
    assert!(client.send_inbound(&menu).unwrap().duplicate);

    // A download that failed joins as what was lost, with the text after it.
    let mut lost = dm("p2", "");
    lost.content_blocks.clear();
    lost.transport_meta = json!({"attachment_errors": [{"name": "a.heic", "reason": "timed out"}]});
    client.send_inbound(&lost).unwrap();
    client.send_inbound(&dm("t3", "did you get it?")).unwrap();
    assert_eq!(steered(&rig), 4);

    // A voice note joins once it is transcribed, and the text after it follows it.
    client.send_inbound(&voice_note(&rig, "v1")).unwrap();
    client.send_inbound(&dm("t4", "sorry, at 6")).unwrap();
    ear.0.wait_reached(1);
    assert_eq!(steered(&rig), 4);
    ear.0.release();
    wait_for("the voice note and its text", || steered(&rig) == 6);

    gate.release();
    assert!(rig.host.wait_idle(T));
    let turns = turns.lock().unwrap();
    let [(_, heard)] = turns.as_slice() else {
        panic!("one turn takes it all: {turns:?}");
    };
    let expected = [
        ("this menu\n[attachment attachment:chat-dm:p1.png", 1),
        ("any good?", 0),
        (
            "[attachment \"a.heic\" could not be received: timed out]",
            0,
        ),
        ("did you get it?", 0),
        ("[attachment attachment:chat-dm:v1.m4a", 0),
        ("sorry, at 6", 0),
    ];
    assert_eq!(heard.len(), expected.len(), "{heard:?}");
    for ((words, pictures), (start, shown)) in heard.iter().zip(expected) {
        assert!(words.starts_with(start), "{words:?}");
        assert_eq!(*pictures, shown, "{words:?}");
    }
    assert!(heard[4].0.contains("call me back"), "{heard:?}");
    for key in ["t1", "p1", "t2", "p2", "t3", "v1", "t4"] {
        let key = format!("chat:chat-dm:{key}");
        assert_eq!(status(&rig, &key), Some(TurnStatus::Completed), "{key}");
    }
    client.shutdown();
}

/// Hears "call me back", once the test puts it online. Until then setting it up fails.
#[derive(Debug, Default)]
struct NewEar {
    online: AtomicBool,
    begun: bool,
    tries: std::sync::atomic::AtomicUsize,
}

impl ouro_sense_host::transcribe::Transcriber for NewEar {
    fn transcribe(&self, _: &std::path::Path) -> Result<String, String> {
        self.set_up()?;
        Ok("call me back".into())
    }

    fn ready(&self) -> bool {
        self.online.load(Ordering::SeqCst)
    }

    fn begun(&self) -> bool {
        self.begun
    }

    fn set_up(&self) -> Result<(), String> {
        self.tries.fetch_add(1, Ordering::SeqCst);
        self.ready().then_some(()).ok_or("no network".into())
    }
}

#[test]
fn a_start_gets_what_hears_only_to_finish_an_earlier_download() {
    for begun in [false, true] {
        let ear = Arc::new(NewEar {
            begun,
            ..NewEar::default()
        });
        let rig = rig_with(FnRunner::new(|_, _| TurnReply::Text("ok".into())), |c| {
            c.media.transcriber = Some(ear.clone())
        });
        rig.host.get_ready_for_files();
        if begun {
            wait_for("the first try to fail", || {
                !host_events(&rig, "files_not_ready").is_empty()
            });
        }
        let (client, _rec) = connected(&rig, text_caps());
        client.send_inbound(&dm("hello", "hello")).unwrap();
        assert!(rig.host.wait_idle(T));
        assert_eq!(ear.tries.load(Ordering::SeqCst) > 0, begun);
        client.shutdown();
    }
}

#[test]
fn an_agent_no_sense_brings_photos_to_gets_no_ffmpeg_and_clears_what_an_earlier_try_left() {
    static GETS: AtomicUsize = AtomicUsize::new(0);
    static CLEARS: AtomicUsize = AtomicUsize::new(0);
    let ear = Arc::new(NewEar {
        begun: true,
        ..NewEar::default()
    });
    let started = |senses: &[&str], has_ffmpeg: bool| {
        let rig = rig_with(echo_runner(), |c| {
            let like = c.senses[0].clone();
            c.senses = (senses.iter())
                .map(|id| SenseBinding {
                    sense_id: (*id).into(),
                    ..like.clone()
                })
                .collect();
            c.media.transcriber = Some(ear.clone());
            c.media.ffmpeg = if has_ffmpeg {
                || {
                    Ok(ouro_sense_host::preview::Ffmpeg {
                        ffmpeg: "ffmpeg".into(),
                        ffprobe: "ffprobe".into(),
                        timeout: T,
                    })
                }
            } else {
                || Err("ffmpeg is not installed".into())
            };
            c.media.get_ffmpeg = Some(|| {
                GETS.fetch_add(1, Ordering::SeqCst);
                Err("no network".into())
            });
            c.media.clear_ffmpeg = Some(|| {
                CLEARS.fetch_add(1, Ordering::SeqCst);
            });
        });
        rig.host.get_ready_for_files();
        rig
    };
    started(&[], false);
    assert_eq!(CLEARS.load(Ordering::SeqCst), 1);
    // What hears goes on with its own download, which comes after ffmpeg's where both are due.
    let quiet = started(&["cli", "events", "mail", "voice"], false);
    wait_for("the try to hear", || {
        !host_events(&quiet, "files_not_ready").is_empty()
    });
    assert_eq!(GETS.load(Ordering::SeqCst), 0);
    assert_eq!(CLEARS.load(Ordering::SeqCst), 2);
    assert!(quiet.host.photo_setup().is_none());

    let _sent = started(&["cli", "telegram"], false);
    wait_for("ffmpeg's download", || GETS.load(Ordering::SeqCst) > 0);
    assert_eq!(CLEARS.load(Ordering::SeqCst), 2);
    // Someone installed it after a failed try.
    let _sent = started(&["telegram"], true);
    assert_eq!(CLEARS.load(Ordering::SeqCst), 3);
}

#[test]
fn a_voice_note_sent_during_set_up_is_answered_at_once_and_its_transcript_follows() {
    let (ear, texts) = (
        Arc::new(NewEar {
            begun: true,
            ..NewEar::default()
        }),
        Arc::new(Mutex::new(Vec::<String>::new())),
    );
    let (t, hears) = (texts.clone(), ear.clone());
    let runner = FnRunner::new(move |req, _| {
        t.lock().unwrap().push(req.text.clone());
        TurnReply::Text("ok".into())
    });
    let rig = rig_with(runner, |c| {
        c.media.transcriber = Some(hears);
        c.media.set_up_retry = std::time::Duration::from_millis(20);
    });
    let (client, _rec) = connected(&rig, text_caps());
    rig.host.get_ready_for_files();
    wait_for("the first try to fail", || {
        !host_events(&rig, "files_not_ready").is_empty()
    });

    // Neither the voice note nor what is sent after it waits.
    let mut v1 = voice_note(&rig, "v1");
    v1.transport_meta = json!({"message_guid": "guid-v1"});
    client.send_inbound(&v1).unwrap();
    wait_for("the voice note's turn", || texts.lock().unwrap().len() == 1);
    assert!(rig.host.wait_idle(T));
    client.send_inbound(&dm("t1", "you there?")).unwrap();
    wait_for("the text's turn", || texts.lock().unwrap().len() == 2);
    assert!(rig.host.wait_idle(T));
    let first = texts.lock().unwrap()[0].clone();
    assert!(first.contains("v1.m4a"), "{first}");
    assert!(
        first.contains("open it (no network; trying again); what is in it will follow by itself]"),
        "{first}"
    );

    // However many tries it takes, the transcript comes once.
    ear.online.store(true, Ordering::SeqCst);
    wait_for("the transcript's turn", || texts.lock().unwrap().len() == 3);
    assert!(rig.host.wait_idle(T));
    let late = texts.lock().unwrap()[2].clone();
    assert!(
        late.contains("[what is in the voice note they sent earlier]")
            && late.contains("call me back"),
        "{late}"
    );
    wait_for("word that it is set up", || {
        !host_events(&rig, "files_ready").is_empty()
    });

    // From now on a voice note is heard in its own turn.
    client.send_inbound(&voice_note(&rig, "v2")).unwrap();
    assert!(rig.host.wait_idle(T));

    // A reply to the first one quotes it, not its transcript's message; run again, it is not
    // heard a second time.
    let mut reply = dm("t2", "this one");
    reply.transport_meta = json!({"reply_to": {"message_id": "guid-v1"}});
    v1.idempotency_key = "v1-again".into();
    for p in [reply, v1] {
        client.send_inbound(&p).unwrap();
        assert!(rig.host.wait_idle(T));
    }
    let texts = texts.lock().unwrap();
    assert_eq!(texts.len(), 6, "{texts:?}");
    assert!(texts[3].contains("call me back"), "{texts:?}");
    assert!(texts[4].contains("[replying to "), "{texts:?}");
    assert!(!texts[4].contains("they sent earlier"), "{texts:?}");
    assert!(!texts[5].contains("call me back"), "{texts:?}");
    client.shutdown();
}

/// What went wrong: one voice note sent on for two people was opened for the first of them only.
#[test]
fn a_voice_note_sent_on_for_two_people_is_heard_for_each() {
    let ear = Arc::new(NewEar::default());
    let turns = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let (t, hears) = (turns.clone(), ear.clone());
    let runner = FnRunner::new(move |req, _| {
        let who = req.sender.asked_by.as_ref().and_then(|by| by.who.clone());
        let turn = (who.unwrap_or_default(), req.text.clone());
        t.lock().unwrap().push(turn);
        TurnReply::Text("ok".into())
    });
    let rig = rig_with(runner, |c| {
        c.media.transcriber = Some(hears);
        c.media.set_up_retry = std::time::Duration::from_millis(20);
        c.senses.push(SenseBinding::new(
            "a2a",
            "tok-a2a",
            vec![TransportBinding {
                transport: "a2a".into(),
                trust_ceiling: Trust::Family,
            }],
            true,
        ));
    });
    let (client, _rec) = connect(&rig.host, "a2a", "tok-a2a", text_caps());
    assert!(client.wait_connected(T));
    let send = |key: &str, who: &str| {
        let mut p = voice_note(&rig, "note");
        p.idempotency_key = key.into();
        p.transport = "a2a".into();
        p.conversation_id = "did:key:butler".into();
        p.sender_external_id = "did:key:butler".into();
        p.attachments[0].handle = "attachment:a2a:note".into();
        p.transport_meta = json!({"peer": true, "asked_by": {"trust": "friend", "who": who}});
        client.send_inbound(&p).unwrap();
    };
    let taken = |count: usize| {
        wait_for("the turns", || turns.lock().unwrap().len() >= count);
        assert!(rig.host.wait_idle(T));
        let taken = turns.lock().unwrap().clone();
        assert_eq!(taken.len(), count, "{taken:?}");
        taken
    };
    for (n, who) in ["kit", "zoe"].into_iter().enumerate() {
        send(&format!("for-{who}"), who);
        // The same message again is still one.
        send(&format!("for-{who}"), who);
        let (whose, said) = taken(n + 1).pop().unwrap();
        assert_eq!(whose, who);
        assert!(said.contains("will follow by itself]"), "{said}");
    }
    ear.online.store(true, Ordering::SeqCst);
    let mut late = taken(4).split_off(2);
    late.sort();
    for ((whose, said), who) in late.iter().zip(["kit", "zoe"]) {
        assert_eq!(whose, who);
        assert!(said.contains("call me back"), "{said}");
    }
    // Sent again for her, it is heard at once.
    send("for-zoe-again", "zoe");
    let (_, said) = taken(5).pop().unwrap();
    assert!(said.contains("call me back"), "{said}");
    client.shutdown();
}

#[test]
fn a_bare_reaction_holds_up_nothing_sent_after_it() {
    let (rig, gate, _ear, turns) = files_rig();
    let (client, rec) = connected(&rig, text_caps());
    let heart = |key: &str| {
        let mut p = dm(key, "");
        p.content_blocks = vec![ContentBlock::Reaction {
            target_external_id: "m1".into(),
            name: "heart".into(),
        }];
        p
    };
    client.send_inbound(&dm("t1", "plan my evening")).unwrap();
    gate.wait_reached(1);
    for p in [
        dm("t2", "not too late"),
        heart("r1"),
        dm("t3", "and somewhere near"),
        heart("r2"),
        photo(&rig, "p1", "like this"),
    ] {
        client.send_inbound(&p).unwrap();
    }
    wait_for("the texts and the photo", || steered(&rig) == 3);
    gate.release();
    assert!(rig.host.wait_idle(T));
    // One turn, one answer: no reaction ran a model.
    let taken = turns.lock().unwrap().clone();
    let [(_, heard)] = taken.as_slice() else {
        panic!("one turn takes it all: {turns:?}");
    };
    let words: Vec<&str> = heard.iter().map(|(words, _)| words.as_str()).collect();
    assert_eq!(words[..2], ["not too late", "and somewhere near"]);
    assert!(words[2].starts_with("like this"), "{words:?}");
    assert_eq!(rec.texts(), ["ok"]);
    for key in ["t1", "t2", "r1", "t3", "r2", "p1"] {
        let key = format!("chat:chat-dm:{key}");
        assert_eq!(status(&rig, &key), Some(TurnStatus::Completed), "{key}");
    }

    // What needs a turn of its own still holds up what follows it, a reaction before it or not.
    client.send_inbound(&dm("t4", "plan tomorrow")).unwrap();
    gate.wait_reached(2);
    client.send_inbound(&heart("r3")).unwrap();
    client
        .send_inbound(&queued(dm("q1", "its own turn")))
        .unwrap();
    client.send_inbound(&dm("t5", "after it")).unwrap();
    assert_eq!(steered(&rig), 3);
    gate.release();
    gate.wait_reached(3);
    gate.release();
    assert!(rig.host.wait_idle(T));
    let after = vec![("after it".to_string(), 0)];
    assert_eq!(
        turns.lock().unwrap()[1..],
        [
            ("plan tomorrow".to_string(), vec![]),
            ("its own turn".into(), after)
        ]
    );
    client.shutdown();
}

#[test]
fn a_voice_note_still_being_heard_when_the_turn_ends_runs_next_and_is_heard_once() {
    let (rig, gate, ear, turns) = files_rig();
    let (client, _rec) = connected(&rig, text_caps());
    client.send_inbound(&dm("t1", "plan my evening")).unwrap();
    gate.wait_reached(1);
    client.send_inbound(&voice_note(&rig, "v1")).unwrap();
    client.send_inbound(&dm("t2", "sorry, at 6")).unwrap();
    ear.0.wait_reached(1);
    gate.release();
    wait_for("the first turn", || turns.lock().unwrap().len() == 1);
    // Heard once: a second hearing would wait at the ear for good.
    ear.0.release();
    gate.wait_reached(2);
    gate.release();
    assert!(rig.host.wait_idle(T));
    let turns = turns.lock().unwrap();
    assert_eq!(turns[0].1, []);
    assert!(turns[1].0.contains("call me back"), "{turns:?}");
    assert_eq!(turns[1].1, [("sorry, at 6".to_string(), 0)]);
    client.shutdown();
}

#[test]
fn a_photo_that_waited_out_a_restart_joins_the_turn_ahead_of_it() {
    let (rig, gate, _ear, turns) = files_rig();
    for p in [
        dm("t1", "plan my evening"),
        photo(&rig, "p1", "this menu"),
        dm("t2", "any good?"),
    ] {
        let key = format!("chat:chat-dm:{}", p.idempotency_key);
        let payload = json!({"sense_id": "chat", "key": key, "params": p, "bound_approval": null});
        let event = ouro_arc::InboundEvent {
            transport: "chat-dm",
            idempotency_key: &key,
            payload: &payload,
        };
        rig.store.record_inbound(&event, 1).unwrap();
    }
    let (client, _rec) = connected(&rig, text_caps());
    gate.wait_reached(1);
    wait_for("the photo and its text", || steered(&rig) == 2);
    gate.release();
    assert!(rig.host.wait_idle(T));
    let turns = turns.lock().unwrap();
    let [(_, heard)] = turns.as_slice() else {
        panic!("one turn takes it all: {turns:?}");
    };
    assert!(heard[0].0.starts_with("this menu"), "{heard:?}");
    assert_eq!((heard[0].1, heard[1].0.as_str()), (1, "any good?"));
    client.shutdown();
}

pub(crate) fn typing_caps() -> Capabilities {
    Capabilities {
        typing: true,
        ..text_caps()
    }
}

/// The test holds monotonic time still until the host has acknowledged the whole burst.
pub(crate) struct BurstClock {
    pub(crate) wall: ManualClock,
    elapsed: ManualClock,
    origin: Instant,
}

impl BurstClock {
    pub(crate) fn new() -> Self {
        Self {
            wall: ManualClock::new(1_800_000_000_000),
            elapsed: ManualClock::new(0),
            origin: Instant::now(),
        }
    }

    pub(crate) fn settle(&self) {
        self.elapsed.advance(SETTLE_MS);
    }
}

impl Clock for BurstClock {
    fn now_ms(&self) -> u64 {
        self.wall.now_ms()
    }

    fn instant(&self) -> Instant {
        self.origin + Duration::from_millis(self.elapsed.now_ms())
    }
}

// 10 ms matches the existing test polling cadence; the test, not this wait, ends the quiet.
const SETTLE_MS: u64 = 10;

pub(crate) fn burst_rig(clock: Arc<BurstClock>, runner: Arc<dyn TurnRunner>) -> Rig {
    rig_on(clock, runner, |c| c.settle_ms = SETTLE_MS)
}

#[test]
fn a_quick_correction_is_part_of_the_message_it_corrects() {
    let clock = Arc::new(BurstClock::new());
    let rig = burst_rig(
        clock.clone(),
        Scripted::new(|req, _| TurnReply::Text(req.text.clone())),
    );
    let (client, rec) = connected(&rig, typing_caps());
    let mut first = dm("b1", "also everyone else's flight is 1");
    first.transport_meta = json!({"message_id": "m1", "attachment_errors": [{"name": "a.heic"}]});
    client.send_inbound(&first).unwrap();
    // Four seconds of wall time pass while the test holds the quiet-period clock still.
    clock.wall.advance(4_000);
    let mut fix = dm("b2", "**4");
    fix.transport_meta = json!({"message_id": "m2", "attachment_errors": [{"name": "b.heic"}]});
    client.send_inbound(&fix).unwrap();
    clock.settle();
    assert!(rig.host.wait_idle(T));
    let texts = rec.texts();
    assert_eq!(texts.len(), 1, "one turn, one reply: {texts:?}");
    let at = |what: &str| texts[0].find(what).unwrap_or_else(|| panic!("{texts:?}"));
    // Each keeps its own id, so each can be answered where it was written.
    assert!(at("[message m1]\nalso") < at("[message m2]\n**4"));
    assert!(texts[0].contains("a.heic") && texts[0].contains("b.heic"));
    for key in ["b1", "b2"] {
        let key = format!("chat:chat-dm:{key}");
        assert_eq!(status(&rig, &key), Some(TurnStatus::Completed));
    }
    client.shutdown();
}

/// The turn's `send_message` address names a thread only when all it opens with was written there.
#[test]
fn a_turn_is_addressed_to_the_thread_it_was_written_in() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let a = asked.clone();
    let runner = Scripted::new(move |req, _| {
        a.lock().unwrap().push(req.text.clone());
        let to = req.reply_to.as_ref().unwrap();
        TurnReply::Text(to.in_reply_to.clone().unwrap_or("main chat".into()))
    });
    let clock = Arc::new(BurstClock::new());
    let rig = burst_rig(clock.clone(), runner);
    let (client, rec) = connected(&rig, typing_caps());
    type Burst = &'static [(&'static str, Option<&'static str>)];
    let turns: [(Burst, &str); 5] = [
        (&[("m1", None)], "main chat"),
        (&[("m2", Some("a1"))], "m2"),
        (&[("m3", Some("a1")), ("m4", Some("a1"))], "m4"),
        (&[("m5", Some("a1")), ("m6", None)], "main chat"),
        (&[("m7", Some("a1")), ("m8", Some("a2"))], "main chat"),
    ];
    for (burst, _) in turns {
        for (id, thread) in burst {
            let mut message = dm(id, "hm");
            message.transport_meta = json!({"message_id": id});
            if let Some(root) = thread {
                message.transport_meta["reply_to"] = json!({"message_id": root});
            }
            client.send_inbound(&message).unwrap();
        }
        clock.settle();
        assert!(rig.host.wait_idle(T));
    }
    assert_eq!(rec.texts(), turns.map(|(_, to)| to));
    // Each message is headed once, and where two were written apart, each says its own address.
    for ((burst, _), asked) in turns.iter().zip(asked.lock().unwrap().iter()) {
        let apart = burst.iter().any(|(_, thread)| *thread != burst[0].1);
        let note = "\n[These messages have different reply_to addresses. ";
        assert_eq!(asked.contains(note), apart, "{asked}");
        // Of two threads it would send a thread's answer to the main chat.
        let in_main = burst.iter().any(|(_, thread)| thread.is_none());
        let leave_out = asked.contains("leave in_reply_to out");
        assert_eq!(leave_out, apart && in_main, "{asked}");
        let words = ouro_sense_host::host::split_headings(asked).1;
        assert_eq!(words, vec!["hm"; burst.len()].join("\n"), "{asked}");
        for (id, thread) in burst.iter().filter(|(_, thread)| thread.is_some()) {
            let heading = format!("[message {id}, replying to message {}", thread.unwrap());
            assert_eq!(asked.matches(&heading).count(), 1, "{asked}");
            let to = asked.contains(&format!("\"in_reply_to\":\"{id}\""));
            assert_eq!(to, apart, "{asked}");
        }
    }

    // One another machine brought isn't here to answer, so the answer goes under what it answers.
    for (key, thread) in [("m9", Some("a1")), ("m10", None)] {
        let mut message = dm(key, "hm");
        message.transport_meta = json!({"message_guid": key, "brought_by": "studio"});
        if let Some(root) = thread {
            message.transport_meta["reply_to"] = json!({"message_id": root});
        }
        client.send_inbound(&message).unwrap();
        clock.settle();
        assert!(rig.host.wait_idle(T));
    }
    assert_eq!(rec.texts()[5..], ["a1", "main chat"]);
    // What the agent writes as plain text goes to the same place.
    for sent in rec.outbound.lock().unwrap().iter() {
        let under = sent.in_reply_to.as_deref().unwrap_or("main chat");
        assert_eq!(under, sent.text);
    }
    client.shutdown();
}

#[test]
fn a_photo_and_its_question_are_one_turn() {
    let clock = Arc::new(BurstClock::new());
    let rig = burst_rig(
        clock.clone(),
        Scripted::new(|req, _| TurnReply::Text(req.text.clone())),
    );
    let (client, rec) = connected(&rig, typing_caps());
    let mut photo = dm("p1", "");
    photo.content_blocks.clear();
    photo.attachments = vec![AttachmentRef {
        handle: "a1".into(),
        mime: "image/jpeg".into(),
        bytes: 1,
        name: Some("menu.jpg".into()),
        path: None,
    }];
    client.send_inbound(&photo).unwrap();
    client.send_inbound(&dm("p2", "what's good here?")).unwrap();
    clock.settle();
    assert!(rig.host.wait_idle(T));
    let texts = rec.texts();
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("what's good here?"), "{texts:?}");
    assert!(texts[0].contains("menu.jpg"), "{texts:?}");
    client.shutdown();
}

#[test]
fn only_plain_talk_where_people_type_waits_for_a_burst() {
    // Far past the test's patience: anything that waited here would fail it.
    let runner = Scripted::new(|req, _| TurnReply::Text(req.text.clone()));
    let rig = rig_with(runner, |c| c.settle_ms = 3_600_000);
    let (client, rec) = connected(&rig, text_caps());
    client.send_inbound(&dm("w1", "no typing here")).unwrap();
    assert!(rig.host.wait_idle(T));
    client.shutdown();
    let (client, typed) = connected(&rig, typing_caps());
    client
        .send_inbound(&queued(dm("w2", "its own turn")))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts().len() + typed.texts().len(), 2);
    client.shutdown();
}

#[test]
fn a_burst_that_needs_approval_asks_once_for_all_of_it() {
    let runs = Arc::new(Mutex::new(Vec::new()));
    let seen = runs.clone();
    let runner = Scripted::new(move |req, _| {
        seen.lock().unwrap().push(req.text.clone());
        TurnReply::NeedsApproval(ApprovalPrompt {
            checkpoint_id: "cp1".into(),
            digest: "dig1".into(),
            summary: "Book flight".into(),
            min_trust: Trust::Friend,
            expires_at_ms: u64::MAX,
        })
    });
    let clock = Arc::new(BurstClock::new());
    let rig = burst_rig(clock.clone(), runner);
    let (client, _rec) = connected(&rig, typing_caps());
    client.send_inbound(&dm("n1", "book the 1 pm")).unwrap();
    client.send_inbound(&dm("n2", "**4")).unwrap();
    clock.settle();
    assert!(rig.host.wait_idle(T));
    assert_eq!(*runs.lock().unwrap(), ["book the 1 pm\n**4"]);
    client.shutdown();
}

/// What a turn's saved steps hold is recorded as its own while it runs, for a restart that cuts it
/// off (ouroboros#3554), and taken back when the turn ends without an answer for it.
#[test]
fn a_message_in_a_turns_saved_steps_is_its_own_until_it_ends_without_an_answer() {
    for (reply, answers) in [
        (TurnReply::Text("both".into()), true),
        (
            TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: "no".into(),
            },
            false,
        ),
        (
            TurnReply::Refused {
                reason: "safety".into(),
                already_sent: false,
            },
            true,
        ),
        (TurnReply::RefusalUnconfirmed, false),
    ] {
        let refused = matches!(reply, TurnReply::Refused { .. });
        let gate = Arc::new(Gate::default());
        let g = gate.clone();
        let rig = rig_with(
            Scripted::new(move |req, _| {
                // The turn that answers for a failed one fails too.
                if req.text == "one" {
                    g.pass();
                    assert_eq!(req.cancel.take_steering(), ["two"]);
                    g.pass();
                    assert_eq!(req.cancel.take_steering(), ["three"]);
                    g.pass();
                }
                reply.clone()
            }),
            |_| {},
        );
        let (client, _rec) = connected(&rig, text_caps());
        let [one, two, three] = ["k1", "k2", "k3"].map(|id| format!("chat:chat-dm:{id}"));
        let joined = |key: &str| rig.store.joined_turn(key).unwrap();
        client.send_inbound(&dm("k1", "one")).unwrap();
        gate.wait_reached(1);
        client.send_inbound(&dm("k2", "two")).unwrap();
        rig.host.turn_saved(&one);
        assert_eq!(joined(&two), None, "the turn hasn't read it yet");
        gate.release();
        gate.wait_reached(2);
        rig.host.turn_saved(&one);
        assert_eq!(joined(&two).as_ref(), Some(&one));
        client.send_inbound(&dm("k3", "three")).unwrap();
        gate.release();
        gate.wait_reached(3);
        // The turn answers with `send_message` before its steps are saved.
        rig.host.turn_wrote("chat-dm:c1");
        rig.host.turn_saved(&one);
        assert_eq!(joined(&three).as_ref(), Some(&one));
        gate.release();
        assert!(rig.host.wait_idle(T));
        for key in [&two, &three] {
            assert_eq!(joined(key).is_some(), answers);
            assert_eq!(rig.store.turn_refused(key).unwrap(), refused);
        }
        client.shutdown();
    }
}

/// Each message a turn is given is told of under its own id, a burst's too, once the turn's steps
/// hold it, and a turn's listener ends with the turn (ouroboros#3570).
#[test]
fn a_turns_listener_hears_each_message_it_is_given_once() {
    let gate = Arc::new(Gate::default());
    let g = gate.clone();
    let runner = Scripted::new(move |req, _| {
        g.pass();
        let _ = req.cancel.take_steering();
        g.pass();
        TurnReply::Text("ok".into())
    });
    let clock = Arc::new(BurstClock::new());
    let rig = burst_rig(clock.clone(), runner);
    let (client, _rec) = connected(&rig, typing_caps());
    let say = |id: &str, text: &str| {
        let mut message = dm(id, text);
        message.transport_meta = json!({"message_id": id});
        client.send_inbound(&message).unwrap();
    };
    say("m1", "one");
    say("m2", "two");
    clock.settle();
    gate.wait_reached(1);
    let turn = "chat:chat-dm:m1";
    assert!(rig.host.said("chat:chat-dm:other").is_none());
    let (opened, reads) = rig.host.said(turn).unwrap();
    let said = |said: &Said| (said.message_id.clone().unwrap(), said.text.clone());
    let one = |id: &str, text: &str| (id.to_string(), text.to_string());
    let opened: Vec<_> = opened.iter().map(|opened| said(&opened.said)).collect();
    assert_eq!(opened, [one("m1", "one"), one("m2", "two")]);
    say("m3", "three");
    rig.host.turn_saved(turn);
    let early = reads.try_recv().is_err();
    assert!(early, "the turn hasn't read it yet");
    gate.release();
    gate.wait_reached(2);
    rig.host.turn_saved(turn);
    rig.host.turn_saved(turn);
    let wrote = [Some("a1".to_string()), None].map(|message_id| Said {
        message_id,
        text: "wrote".into(),
        at_ms: Some(7),
    });
    let told = rig.host.tell_wrote(turn, wrote.to_vec(), false).unwrap();
    assert!(
        rig.host
            .tell_wrote("chat:chat-dm:other", vec![], false)
            .is_none()
    );
    rig.host.all_said(turn);
    assert_eq!(told.try_recv(), Err(TryRecvError::Empty), "not told yet");
    let heard: Vec<_> = (reads.iter())
        .map(|told| match told {
            Told::Read(read) => said(&read),
            Told::Wrote { said, .. } => (said.message_id.unwrap_or_default(), said.text),
        })
        .collect();
    assert_eq!(
        heard,
        [one("m3", "three"), one("a1", "wrote"), one("", "wrote")]
    );
    assert_eq!(told.recv(), Err(RecvError), "all told");
    gate.release();
    assert!(rig.host.wait_idle(T));
    client.shutdown();
}

/// Somebody talking over the turn that would have answered didn't make the agent choose silence,
/// so what it owes is tried again: after a recovery talked over, and after a later try.
#[test]
fn an_owed_message_is_tried_again_after_somebody_talks_over_its_answer() {
    let gate = Arc::new(Gate::default());
    let answering = gate.clone();
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = asked.clone();
    let runner = FnRunner::new(move |req, _| {
        if req.clean_context || req.text.contains("[harness: owed]") {
            counted.fetch_add(1, Ordering::SeqCst);
            answering.pass();
            return TurnReply::Silent;
        }
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: "HTTP 400".into(),
        }
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_on(clock.clone(), runner.clone(), |c| {
        c.settle_ms = 0;
        c.outage_replay.tick = None;
    });
    let caps = Capabilities {
        streaming_edits: true,
        actions: vec!["response.cancel".into()],
        ..Capabilities::default()
    };
    let (client, _rec) = connect(&rig.host, "voice", "tok-voice", caps);
    assert!(client.wait_connected(T));
    let said = inbound("phone", "call-1", "+15550100", "v1", "book a table");
    client.send_inbound(&said).unwrap();
    let later = |minutes: u64| {
        for _ in 0..minutes {
            clock.advance(60_000);
            rig.host.poll_outage_replays();
        }
    };
    // The recovery, then two more tries.
    for talked_over in 1..=3 {
        gate.wait_reached(talked_over);
        // It had told them it was on it when somebody spoke, and that isn't an answer.
        runner.wrote.store(true, Ordering::SeqCst);
        client
            .send_barge_in(&BargeIn {
                transport: "phone".into(),
                call_id: "call-1".into(),
                message: None,
            })
            .unwrap();
        wait_for("barge-in handled", || {
            host_events(&rig, "turn_barged_in").len() == talked_over
        });
        gate.release();
        assert!(rig.host.wait_idle(T));
        later(3);
    }
    // Left to finish, it chooses silence, and that ends the tries.
    gate.wait_reached(4);
    gate.release();
    assert!(rig.host.wait_idle(T));
    later(30);
    assert!(rig.host.wait_idle(T));
    assert_eq!(asked.load(Ordering::SeqCst), 4);
    client.shutdown();
}

/// Only a turn that hasn't asked its model yet, and not for longer than the caller cares for. Once
/// its model is done, sending the answer keeps nobody waiting for it to begin.
#[test]
fn someone_waits_while_their_turn_gets_ready() {
    struct Slow(Arc<Gate>);
    impl SenseHandler for Slow {
        fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            self.0.pass();
            Ok(DeliveryReceipt {
                external_message_id: "m1".into(),
                delivered_at: 1,
                other_message_ids: vec![],
            })
        }
    }
    let gate = Arc::new(Gate::default());
    let held = Arc::clone(&gate);
    let runner = Scripted::new(move |req, _| {
        held.pass();
        req.cancel.set_ready(true);
        held.pass();
        TurnReply::Text("yes".into())
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_on(clock.clone(), runner, |c| c.settle_ms = 0);
    let host = rig.host.clone();
    let client = SenseClient::start(
        ClientConfig::new("chat", "tok-chat", text_caps()),
        Arc::new(move || -> std::io::Result<transport::Connection> {
            let (sense, end) = transport::duplex();
            let host = host.clone();
            std::thread::spawn(move || host.serve_connection(end));
            Ok(sense)
        }),
        Arc::new(Slow(Arc::clone(&gate))),
        Arc::new(NullSink),
    );
    assert!(client.wait_connected(T));
    assert!(!rig.host.someone_waits(60_000), "nobody wrote");
    let said = inbound("chat-dm", "c1", "alice-ext", "k1", "are you there?");
    client.send_inbound(&said).unwrap();
    gate.wait_reached(1);
    assert!(rig.host.someone_waits(60_000));
    clock.advance(60_000);
    assert!(!rig.host.someone_waits(60_000), "it has had its minute");
    assert!(rig.host.someone_waits(60_001));
    gate.release();
    gate.wait_reached(2);
    assert!(!rig.host.someone_waits(600_000), "it has asked its model");
    gate.release();
    gate.wait_reached(3);
    assert!(!rig.host.someone_waits(600_000), "its answer is on the way");
    gate.release();
    assert!(rig.host.wait_idle(T));
    client.shutdown();
}

/// A sense that knows everyone who writes, as Teams knows a colleague.
#[derive(Default)]
struct Vouches(Recorder);

impl SenseHandler for Vouches {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.0.outbound(p)
    }
    fn execute_action(&self, r: &ActionRequest) -> ActionResult {
        ActionResult::ok(&r.request_id, json!({"known": true}))
    }
}

/// It can't begin until a turn ends, so nothing else has to make way for it.
#[test]
fn a_chat_that_waits_for_a_place_is_not_someone_waiting() {
    let gate = Arc::new(Gate::default());
    let held = Arc::clone(&gate);
    let runner = Scripted::new(move |req, _| {
        req.cancel.set_ready(true);
        held.pass();
        TurnReply::Text("yes".into())
    });
    let rig = rig_with(runner, |cfg| (cfg.max_queued_turns, cfg.settle_ms) = (1, 0));
    let (client, _) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    let send = |chat: &str, who: &str, key: &str| {
        let sent = client.send_inbound(&inbound("chat-dm", chat, who, key, "are you there?"));
        assert!(sent.unwrap().accepted);
    };
    send("c1", "alice-ext", "k1");
    gate.wait_reached(1);
    send("c2", "erin-ext", "k2");
    assert!(!rig.host.someone_waits(600_000));
    gate.release();
    gate.wait_reached(2);
    gate.release();
    assert!(rig.host.wait_idle(T));
    client.shutdown();
}

/// Neither has a friend record. What waits for one's turn takes none of the other's room, and
/// what the turn has read waits no longer.
#[test]
fn a_colleagues_long_turn_never_shuts_out_another_colleague() {
    let gate = Arc::new(Gate::default());
    let g = gate.clone();
    let rig = rig_with(
        Scripted::new(move |req, _| {
            if req.text == "stay here" {
                g.pass();
                req.cancel.take_steering();
                g.pass();
            }
            TurnReply::Text(req.text.clone())
        }),
        |cfg| cfg.max_queued_turns = 2,
    );
    let host = rig.host.clone();
    let connector = move || -> std::io::Result<transport::Connection> {
        let (plugin_end, host_end) = transport::duplex();
        let host = host.clone();
        std::thread::spawn(move || host.serve_connection(host_end));
        Ok(plugin_end)
    };
    let mut caps = text_caps();
    caps.actions = vec![ActionName::PersonVouch.as_str().into()];
    let heard = Arc::new(Vouches::default());
    let client = SenseClient::start(
        ClientConfig::new("chat", "tok-chat", caps),
        Arc::new(connector),
        heard.clone(),
        Arc::new(MemorySink::default()),
    );
    assert!(client.wait_connected(T));
    let send = |chat: &str, key: &str, text: &str| {
        client.send_inbound(&inbound("chat-dm", chat, chat, key, text))
    };
    let refused = || rig.host.intake_snapshot()["refused_on"].clone();
    send("ann", "a", "stay here").unwrap();
    gate.wait_reached(1);
    send("ann", "a1", "one more").unwrap();
    send("ann", "a2", "and another").unwrap();
    assert_eq!(send("ann", "a3", "again"), Err(ClientError::Backpressure));
    assert!(send("ben", "b", "are you there").unwrap().accepted);
    wait_for("ben's answer while ann's turn runs", || {
        heard.0.texts() == ["are you there"] && rig.host.intake_snapshot()["running"] == 1
    });
    assert_eq!(refused()["chat"]["chats"][0]["count"], 1);
    gate.release();
    gate.wait_reached(2);
    assert_eq!(refused(), json!({}), "the turn read the others");
    send("ann", "a3", "again").unwrap();
    gate.release();
    assert!(rig.host.wait_idle(T));
    client.shutdown();
}

const CHAT: (&str, &str) = ("chat", "tok-chat");

/// Connects `sense` with a handler of the test's own.
fn connected_as(
    host: &ouro_sense_host::host::Host,
    (sense, token): (&str, &str),
    caps: ouro_sense_sdk::Capabilities,
    handler: Arc<dyn SenseHandler>,
) -> SenseClient {
    let host = host.clone();
    let connector = move || -> std::io::Result<transport::Connection> {
        let (plugin_end, host_end) = transport::duplex();
        let host = host.clone();
        std::thread::spawn(move || host.serve_connection(host_end));
        Ok(plugin_end)
    };
    let client = SenseClient::start(
        ClientConfig::new(sense, token, caps),
        Arc::new(connector),
        handler,
        Arc::new(MemorySink::default()),
    );
    assert!(client.wait_connected(T));
    client
}

/// Every turn is busy, one of them with her own: what she adds to it needs no other.
#[test]
fn a_colleague_reaches_her_own_running_turn_while_every_turn_is_busy() {
    let gate = Arc::new(Gate::default());
    let g = gate.clone();
    let rig = rig_with(
        Scripted::new(move |req, _| {
            g.pass();
            TurnReply::Text(req.cancel.take_steering().join(","))
        }),
        |cfg| cfg.max_queued_turns = 1,
    );
    let mut caps = text_caps();
    caps.actions = vec![ActionName::PersonVouch.as_str().into()];
    let heard = Arc::new(Vouches::default());
    let client = connected_as(&rig.host, CHAT, caps, heard.clone());
    let send = |chat: &str, who: &str, key: &str, text: &str| {
        client.send_inbound(&inbound("chat-dm", chat, who, key, text))
    };
    let busy = Err(ClientError::Backpressure);
    send("ann", "ann", "a", "do it").unwrap();
    gate.wait_reached(1);
    assert_eq!(send("ben", "ben", "b", "hello"), busy);
    assert_eq!(send("ann", "ben", "b2", "hello"), busy);
    assert_eq!(rig.host.intake_snapshot()["refused_on"]["chat"]["count"], 2);
    assert!(send("ann", "ann", "a1", "stop").unwrap().accepted);
    assert!(send("ann", "ann", "a1", "stop").unwrap().duplicate);
    assert_eq!(send("ann", "ann", "a2", "wrong file"), busy);
    let refused = rig.host.intake_snapshot()["refused_on"]["chat"].clone();
    // Each once, by its cause.
    assert_eq!(refused["count"], 2);
    assert_eq!(refused["chats"][0]["count"], 1);
    gate.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(heard.0.texts(), ["stop"]);
    assert_eq!(rig.host.intake_snapshot()["refused_on"], json!({}));
    client.shutdown();
}

#[test]
fn a_refusal_is_told_under_no_cause_it_did_not_have() {
    let (read, end) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let gates = (read.clone(), end.clone());
    let rig = rig_with(
        Scripted::new(move |req, _| {
            if req.text == "do it" {
                gates.0.pass();
                req.cancel.take_steering();
            }
            gates.1.pass();
            TurnReply::Silent
        }),
        |cfg| cfg.max_queued_turns = 2,
    );
    let mut caps = text_caps();
    caps.actions = vec![ActionName::PersonVouch.as_str().into()];
    let client = connected_as(&rig.host, CHAT, caps, Arc::new(Vouches::default()));
    let send = |chat: &str, who: &str, key: &str, text: &str| {
        client.send_inbound(&inbound("chat-dm", chat, who, key, text))
    };
    let refused = || rig.host.intake_snapshot()["refused_on"]["chat"].clone();
    let busy = Err(ClientError::Backpressure);
    send("ann", "ann", "a", "do it").unwrap();
    read.wait_reached(1);
    send("ann", "ann", "a1", "one").unwrap();
    send("ann", "ann", "a2", "two").unwrap();
    // Her chat is full, and a turn is free.
    assert_eq!(send("ann", "ann", "a3", "three"), busy);
    send("cat", "cat", "c", "hello").unwrap();
    end.wait_reached(1);
    // Every turn is busy, and then her chat is full too.
    assert_eq!(send("ben", "ben", "b", "hello"), busy);
    assert_eq!(send("ann", "ben", "b2", "hello"), busy);
    let both = refused();
    assert_eq!(both["count"], 1);
    assert_eq!(both["chats"][0]["count"], 2);

    read.release();
    end.wait_reached(2);
    assert_eq!(
        refused(),
        json!({"count": 2, "chats": []}),
        "her chat has room, and the turns are as busy as when both of Ben's were refused"
    );
    end.release();
    end.release();
    assert!(rig.host.wait_idle(T));
    client.shutdown();
}

/// Another copy of the agent that may be answering, until this is another word. The `bool` is
/// whether it says that it gets no iMessage.
struct AnswersLater(Mutex<Say>, bool);

impl Default for AnswersLater {
    fn default() -> Self {
        Self(Mutex::new(Say::Wait), false)
    }
}

impl Copies for AnswersLater {
    fn alone(&self) -> bool {
        false
    }
    fn done(&self, _: &str) -> bool {
        false
    }
    fn given(&self, _: &str) -> Say {
        Say::Act
    }
    fn say(&self, _: &str, _: &str, _: &str, _: Option<&str>) -> Say {
        *self.0.lock().unwrap()
    }
    fn no_other_hears(&self, _: &str, _: u64) -> bool {
        self.1
    }
    fn nobody_on(&self, _: &str, _: u64) -> bool {
        true
    }
}

/// No turn ever runs here, so none ends to say there is room again.
#[test]
fn messages_held_for_another_copy_take_room_until_it_answers_them() {
    let rig = rig_with(
        Scripted::new(|_, _| panic!("the other copy answers")),
        |cfg| {
            cfg.max_queued_turns = 2;
            let transports = vec![TransportBinding {
                transport: "imessage".into(),
                trust_ceiling: Trust::Family,
            }];
            (cfg.senses).push(SenseBinding::new("imessage", "tok-im", transports, true));
        },
    );
    let other = Arc::new(AnswersLater::default());
    rig.host.set_copies(other.clone());
    let (client, _) = connect(&rig.host, "imessage", "tok-im", text_caps());
    assert!(client.wait_connected(T));
    let from = |client: &SenseClient, key: &str| {
        client.send_inbound(&inbound("imessage", "group", "unknown", key, key))
    };
    let send = |key: &str| from(&client, key);
    send("s1").unwrap();
    send("s2").unwrap();
    assert_eq!(send("s3"), Err(ClientError::Backpressure));
    assert!(send("s2").unwrap().duplicate);
    let refused = || rig.host.intake_snapshot()["refused_on"].clone();
    let group = refused()["imessage"]["chats"][0].clone();
    assert_eq!((&group["waiting"], &group["held"]), (&json!(2), &json!(2)));
    assert!(group["started_ms"].is_null());
    client.shutdown();

    // The sense comes back, and its recovery is held up before it reaches them.
    cut_off_send(&rig.store, "imessage", "out:crashed:1");
    let stalled = Arc::new(StallsSends::default());
    let client = connected_as(
        &rig.host,
        ("imessage", "tok-im"),
        text_caps(),
        stalled.clone(),
    );
    stalled.0.wait_reached(1);
    assert_eq!(refused()["imessage"]["chats"][0], group, "each counts once");
    *other.0.lock().unwrap() = Say::Done;
    wait_for("room again", || refused() == json!({}));
    stalled.0.release();
    wait_for("the next message", || from(&client, "s3").is_ok());
    client.shutdown();
}

/// Dana's iMessage chat on a quiet-period clock, beside another copy.
fn held_chat(
    clock: &Arc<BurstClock>,
    other: AnswersLater,
) -> (Rig, Arc<AnswersLater>, SenseClient, Arc<Recorder>) {
    let runner = Scripted::new(|req, _| TurnReply::Text(req.text.clone()));
    let rig = rig_on(clock.clone(), runner, |cfg| {
        cfg.settle_ms = SETTLE_MS;
        let transports = vec![TransportBinding {
            transport: "imessage".into(),
            trust_ceiling: Trust::Family,
        }];
        (cfg.senses).push(SenseBinding::new("imessage", "tok-im", transports, true));
    });
    let other = Arc::new(other);
    rig.host.set_copies(other.clone());
    let (client, rec) = connect(&rig.host, "imessage", "tok-im", typing_caps());
    assert!(client.wait_connected(T));
    (rig, other, client, rec)
}

#[test]
fn a_held_message_only_this_copy_gets_has_been_quiet_since_it_came() {
    let clock = Arc::new(BurstClock::new());
    let (rig, other, client, rec) = held_chat(&clock, AnswersLater(Mutex::new(Say::Wait), true));
    let text = inbound("imessage", "c1", "dana-ext", "h1", "is it done?");
    client.send_inbound(&text).unwrap();
    clock.settle();
    *other.0.lock().unwrap() = Say::Act;
    // The clock stands still from here on.
    wait_for("the answer", || rec.texts().len() == 1);
    assert!(rig.host.wait_idle(T));
}

/// Its answer may be on its way, and shows in the chat by the end of the quiet time.
#[test]
fn a_held_message_another_copy_may_answer_has_its_quiet_time_once_let_go() {
    let clock = Arc::new(BurstClock::new());
    let (rig, other, client, rec) = held_chat(&clock, AnswersLater::default());
    let text = inbound("imessage", "c1", "dana-ext", "h1", "is it done?");
    client.send_inbound(&text).unwrap();
    clock.settle();
    *other.0.lock().unwrap() = Say::Act;
    wait_for("it let go", || {
        let behind = rig.host.behind(rig.host.looks());
        !behind.iter().any(|who| who == "the held messages")
    });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(rec.texts(), Vec::<String>::new());
    clock.settle();
    wait_for("the answer", || rec.texts().len() == 1);
    assert!(rig.host.wait_idle(T));
}

#[test]
fn messages_held_together_are_answered_together() {
    let clock = Arc::new(BurstClock::new());
    let (rig, other, client, rec) = held_chat(&clock, AnswersLater(Mutex::new(Say::Wait), true));
    for (key, text) in [("h1", "flight is 1"), ("h2", "**4")] {
        let text = inbound("imessage", "c1", "dana-ext", key, text);
        client.send_inbound(&text).unwrap();
    }
    clock.settle();
    let held = |since| {
        let behind = rig.host.behind(since);
        behind.iter().any(|who| who == "the held messages")
    };
    let since = rig.host.looks();
    wait_for("a look at both", || !held(since));
    *other.0.lock().unwrap() = Say::Act;
    wait_for("both let go", || !held(rig.host.looks()));
    clock.settle();
    assert!(rig.host.wait_idle(T));
    let said = rec.texts();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].contains("flight is 1") && said[0].contains("**4"),
        "{said:?}"
    );
}

/// The first was let go already when its correction came, and that is held in turn.
#[test]
fn a_correction_still_held_is_part_of_the_message_it_corrects() {
    let clock = Arc::new(BurstClock::new());
    let (rig, other, client, rec) = held_chat(&clock, AnswersLater(Mutex::new(Say::Wait), true));
    let say = |say| *other.0.lock().unwrap() = say;
    let send = |key: &str, text: &str| {
        let text = inbound("imessage", "c1", "dana-ext", key, text);
        client.send_inbound(&text).unwrap();
    };
    let held = |since| {
        let behind = rig.host.behind(since);
        behind.iter().any(|who| who == "the held messages")
    };
    send("h1", "flight is 1");
    clock.elapsed.advance(SETTLE_MS - 1);
    say(Say::Act);
    wait_for("the first let go", || !held(rig.host.looks()));
    say(Say::Wait);
    send("h2", "**4");
    // The first has been quiet for long enough by now, and its sender hasn't.
    clock.elapsed.advance(1);
    let since = rig.host.looks();
    wait_for("a look at the second", || !held(since));
    assert_eq!(rec.texts(), Vec::<String>::new());
    say(Say::Act);
    wait_for("the second let go", || !held(rig.host.looks()));
    clock.settle();
    assert!(rig.host.wait_idle(T));
    let said = rec.texts();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("flight is 1") && said[0].contains("**4"));
}

/// Blocks the worker that reports messages a turn never read.
struct Stalls(Gate);

impl ouro_core::telemetry::TelemetrySink for Stalls {
    fn emit(&self, event: TelemetryEvent) {
        if event.name == "steer_requeued" {
            self.0.pass();
        }
    }
}

/// The worker that ran a chat's turn takes another chat, and one that ends meanwhile starts the
/// first chat's next. What the first turn took in is settled by then.
#[test]
fn a_chats_next_turn_starts_after_what_the_last_one_took_in_is_settled() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("staging")).unwrap();
    let store = ouro_arc::ArcStore::open_bundle(dir.path()).unwrap();
    let [first, second] = <[Arc<Gate>; 2]>::default();
    let (one, two, seen) = (first.clone(), second.clone(), store.clone());
    let found = Arc::new(Mutex::new(None));
    let find = found.clone();
    let runner = Scripted::new(move |req, _| {
        match req.text.lines().last().unwrap_or_default() {
            "break" => {
                one.pass();
                req.cancel.take_steering();
                one.pass();
                panic!("the runner broke");
            }
            "hold" => two.pass(),
            "last" => {
                let took = seen.turn_attempt("chat:chat-dm:a2").unwrap().unwrap();
                *find.lock().unwrap() = Some(took.status);
            }
            _ => {}
        }
        TurnReply::Silent
    });
    let mut cfg = config(dir.path());
    (cfg.max_queued_turns, cfg.max_turn_attempts, cfg.settle_ms) = (2, 1, 0);
    let stalls = Arc::new(Stalls(Gate::default()));
    let host = ouro_sense_host::host::Host::new(ouro_sense_host::host::HostParts {
        config: cfg,
        store,
        friends: Arc::new(ouro_sense_host::friends::StaticFriends(friends())),
        runner,
        clock: Arc::new(ouro_core::exec::SystemClock),
        telemetry: stalls.clone(),
    });
    let (client, _) = connect(&host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    let bob = |chat: &str, key: &str, text: &str| {
        let message = inbound("chat-dm", chat, "bob-ext", key, text);
        client.send_inbound(&message).unwrap();
    };
    client.send_inbound(&dm("a", "break")).unwrap();
    first.wait_reached(1);
    client.send_inbound(&dm("a2", "taken in")).unwrap();
    bob("c2", "b", "hold");
    second.wait_reached(1);
    bob("c3", "c", "waits");
    first.release();
    first.wait_reached(2);
    client.send_inbound(&dm("a3", "last")).unwrap();
    first.release();
    // That worker is stuck telling of `a3`; the other one goes on to it.
    stalls.0.wait_reached(1);
    second.release();
    wait_for("the chat's next turn", || found.lock().unwrap().is_some());
    assert_eq!(*found.lock().unwrap(), Some(TurnStatus::Abandoned));
    stalls.0.release();
    assert!(host.wait_idle(T));
    client.shutdown();
}

/// Holds every send at a gate.
#[derive(Default)]
struct StallsSends(Gate);

impl SenseHandler for StallsSends {
    fn recover_outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.outbound(p)
    }
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.0.pass();
        Ok(DeliveryReceipt {
            external_message_id: p.idempotency_key,
            delivered_at: 1,
            other_message_ids: vec![],
        })
    }
}

/// Journals a send that a crash cut off just now.
fn cut_off_send(store: &ouro_arc::ArcStore, transport: &str, key: &str) {
    let payload = serde_json::to_value(OutboundParams {
        in_reply_to: None,
        meta: ouro_sense_sdk::HostMeta {
            nonce: String::new(),
            seq: 0,
        },
        idempotency_key: key.into(),
        transport: transport.into(),
        conversation_id: "elsewhere".into(),
        thread_id: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "half-sent".into(),
        composed_ui: None,
        attachments: vec![],
        asked_by: None,
    })
    .unwrap();
    let digest: String = {
        use sha2::{Digest, Sha256};
        Sha256::digest(ouro_sense_sdk::canonical_json(&payload).as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    store
        .begin_side_effect_with_payload(
            &ouro_arc::SideEffectAttempt {
                idempotency_key: key,
                action: "sense.outbound",
                digest: &digest,
                supports_idempotency: true,
                can_reconcile: false,
            },
            &payload,
            None,
            ouro_sense_sdk::now_ms(),
        )
        .unwrap();
}

/// What waited from people the agent doesn't know takes the same room after a restart.
#[test]
fn a_restart_gives_a_flooded_chat_no_more_room() {
    let gate = Arc::new(Gate::default());
    let g = gate.clone();
    let runner = Scripted::new(move |req, _| {
        if req.text.contains("first") {
            g.pass();
        }
        TurnReply::Silent
    });
    let rig = rig_with(runner.clone(), |cfg| {
        (cfg.max_queued_turns, cfg.settle_ms) = (2, 0);
    });
    let (client, _) = connected(&rig, text_caps());
    let opening = dm("a", "first");
    let group = opening.conversation_id.clone();
    let stranger = |client: &SenseClient, key: &str| {
        client.send_inbound(&inbound("chat-dm", &group, "unknown", key, key))
    };
    client.send_inbound(&opening).unwrap();
    gate.wait_reached(1);
    stranger(&client, "s1").unwrap();
    stranger(&client, "s2").unwrap();
    let mut cfg = config(rig.dir.path());
    (cfg.max_queued_turns, cfg.settle_ms) = (2, 0);
    let again = ouro_sense_host::host::Host::new(ouro_sense_host::host::HostParts {
        config: cfg,
        store: ouro_arc::ArcStore::open_bundle(rig.dir.path()).unwrap(),
        friends: Arc::new(ouro_sense_host::friends::StaticFriends(friends())),
        runner,
        clock: Arc::new(ouro_core::exec::SystemClock),
        telemetry: Arc::new(MemorySink::default()),
    });
    client.shutdown();
    cut_off_send(&rig.store, "chat-dm", "out:crashed:1");
    let stalled = Arc::new(StallsSends::default());
    let client = connected_as(&again, CHAT, text_caps(), stalled.clone());
    // The send is tried again first, so what waited isn't back yet, but its room is taken.
    stalled.0.wait_reached(1);
    std::thread::scope(|scope| {
        // The sense hears the answer only once it is done with that send.
        let s3 = scope.spawn(|| stranger(&client, "s3"));
        let load = || again.intake_snapshot();
        wait_for("the refusal", || load()["refused_on"].get("chat").is_some());
        let load = load();
        assert_eq!(load["turns"], json!([]));
        let full = &load["refused_on"]["chat"]["chats"][0];
        assert_eq!((&full["waiting"], &full["held"]), (&json!(2), &json!(0)));
        stalled.0.release();
        assert_eq!(s3.join().unwrap(), Err(ClientError::Backpressure));
    });
    gate.wait_reached(2);
    wait_for("what waited", || {
        again.intake_snapshot()["turns"][0]["queued"] == 2
    });
    assert_eq!(stranger(&client, "s3"), Err(ClientError::Backpressure));
    gate.release();
    gate.release();
    assert!(again.wait_idle(T));
    stranger(&client, "s3").expect("room again");
    client.shutdown();
}

/// Another copy of the agent, which takes the chat's channel when told to.
#[derive(Default)]
struct TakesTheChannel(AtomicBool);

impl Copies for TakesTheChannel {
    fn refuses(&self, _: &str) -> Option<Refusal> {
        (self.0.load(Ordering::SeqCst)).then(|| Refusal::Has("studio".into()))
    }
    fn alone(&self) -> bool {
        true
    }
    fn done(&self, _: &str) -> bool {
        false
    }
    fn given(&self, _: &str) -> Say {
        Say::Act
    }
    fn say(&self, _: &str, _: &str, _: &str, _: Option<&str>) -> Say {
        Say::Act
    }
    fn nobody_on(&self, _: &str, _: u64) -> bool {
        true
    }
}

/// The send itself is the first to find out that the channel moved.
#[test]
fn an_answer_held_back_because_its_channel_moved_counts_as_never_sent() {
    let other = Arc::new(TakesTheChannel::default());
    let moves = other.clone();
    let rig = rig_with(
        Scripted::new(move |_, _| {
            moves.0.store(true, Ordering::SeqCst);
            TurnReply::Text("an answer".into())
        }),
        |_| {},
    );
    rig.host.set_copies(other);
    let (client, rec) = connected(&rig, text_caps());
    client.send_inbound(&dm("m1", "hello")).unwrap();
    assert!(rig.host.wait_idle(T));
    let turns = rig.store.recent_turns(0, 9).unwrap();
    assert_eq!(turns[0].went_out, Some(false));
    assert!(rec.texts().is_empty());
    client.shutdown();
}

/// Another computer that takes the channel back must not answer again.
#[test]
fn an_answer_written_with_send_message_counts_as_sent() {
    let refused = TurnReply::Refused {
        reason: "refusal".into(),
        already_sent: true,
    };
    for (reply, went_out) in [
        (TurnReply::Sent, Some(true)),
        (refused, Some(true)),
        (TurnReply::Silent, None),
    ] {
        let rig = rig_with(Scripted::new(move |_, _| reply.clone()), |_| {});
        let (client, _) = connected(&rig, text_caps());
        client.send_inbound(&dm("m1", "hello")).unwrap();
        assert!(rig.host.wait_idle(T));
        let turns = rig.store.recent_turns(0, 9).unwrap();
        assert_eq!(turns[0].went_out, went_out);
        client.shutdown();
    }
}
