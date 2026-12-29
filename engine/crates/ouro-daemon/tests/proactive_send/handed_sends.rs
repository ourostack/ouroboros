use super::{FAMILY_PHONE, HOLD, WAIT, World, sent_by};
use ouro_arc::{ArcStore, QueryOptions};
use ouro_core::message::sendable_messages;
use ouro_core::policy::ApprovalAnswer;
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelRequest, StopReason, Trust, Usage,
};
use ouro_daemon::recent_exchange::recent_exchange;
use ouro_daemon::sense_bridge::DaemonTurnRunner;
use ouro_daemon::{Daemon, TurnReport, TurnRequest};
use ouro_mind::LaneName;
use ouro_mind::testing::ScriptedModel;
use ouro_sense_host::runner::TurnRunner;
use serde_json::json;

const CHAT: &str = "imessage:bridge";
const LINE: &str = "The bridge is open.";
const QUOTE: &str = "The bridge is closed.";

fn send(daemon: &Daemon) -> bool {
    let host = daemon.sense_host().unwrap();
    daemon
        .outbound_recorder("send_message")
        .send(&host, "imessage", "bridge", LINE, "bridge-1", Some("cli:w"))
        .unwrap()
        .steered
}

fn turn(world: &World, text: &str, trust: Trust, model: &ScriptedModel) -> TurnReport {
    let mut request = TurnRequest::new(CHAT, text);
    request.inbound_key = Some(world.next_key("turn"));
    request.trust = trust;
    world.daemon.run_turn(&request, model).unwrap()
}

fn reply(tokens: u64) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta("Noted.".into()),
        ModelEvent::Usage(Usage {
            input_tokens: tokens,
            ..Usage::default()
        }),
        ModelEvent::Stop(StopReason::EndTurn),
    ]
}

fn check_send(world: &World, request: &ModelRequest) {
    let messages = sendable_messages(&request.messages);
    let shown: Vec<_> = messages.iter().map(|m| m.text()).collect();
    let now = world.daemon.clock().now_ms();
    let exchange = recent_exchange(&world.daemon, CHAT, Trust::Friend, now);
    let family = recent_exchange(&world.daemon, CHAT, Trust::Family, now);
    let prompt = shown.join("\n");
    let sent = world
        .outbox
        .sent()
        .iter()
        .filter(|(_, text)| text == LINE)
        .count();
    println!("Original deliveries: {sent}");
    let mut counts = Vec::new();
    for (surface, text) in [("Next request", &prompt), ("Recent exchange", &exchange)] {
        let records: Vec<_> = text.lines().filter(|line| line.contains(LINE)).collect();
        println!("{surface}: {records:?}");
        counts.push(records.len());
        assert!(
            records
                .iter()
                .all(|line| line.ends_with(&format!(" at 2023-11-14T22:13:20Z] {LINE}")))
        );
        assert!(!text.contains(QUOTE));
        assert!(!text.contains("PRIVATE"));
    }
    assert_eq!(counts, [1, 1]);
    assert_eq!(family.matches(&sent_by("cli:w", LINE)).count(), 1);
    assert!(!family.contains(QUOTE));
    assert_eq!(sent, 1);
}

#[test]
fn a_refusal_after_continuation_and_approval_keeps_the_send() {
    check_refused_approval(Refusal::Direct);
}

#[test]
fn overflow_during_approval_keeps_the_refused_turn_masked() {
    check_refused_approval(Refusal::Overflow);
}

#[test]
fn overflow_after_a_retry_masks_the_first_attempt_too() {
    check_refused_approval(Refusal::Retry);
}

#[test]
fn a_send_between_approval_retirement_and_host_settlement_cannot_erase_another() {
    check_refused_approval(Refusal::HostWindow);
}

#[test]
fn a_later_live_push_does_not_overtake_an_earlier_provisional_send() {
    check_refused_approval(Refusal::LiveWindow);
}

#[derive(Clone, Copy, PartialEq)]
enum Refusal {
    Direct,
    Overflow,
    Retry,
    HostWindow,
    LiveWindow,
}

fn check_refused_approval(case: Refusal) {
    let (world, clock) = World::at_send_time();
    let overflow = matches!(case, Refusal::Overflow | Refusal::Retry);
    if overflow {
        // In the retry case the overflow cut lands just after the first opening.
        let earlier = ScriptedModel::new(Box::new(|_, _| Ok(reply(0))));
        for _ in 0..if case == Refusal::Retry { 5 } else { 1 } {
            turn(&world, "Earlier", Trust::Family, &earlier);
        }
    }
    let mut request = TurnRequest::new(CHAT, "PRIVATE booking");
    request.inbound_key = Some(world.next_key("booking"));
    request.trust = Trust::Family;
    if case == Refusal::Retry {
        let interrupted = ScriptedModel::new(Box::new(|_, step| {
            if step == 0 {
                return Ok(vec![
                    ModelEvent::TextDelta("PRIVATE first attempt".into()),
                    ModelEvent::Stop(StopReason::MaxTokens),
                ]);
            }
            Err(ModelError::InvalidRequest("interrupted".into()))
        }));
        let error = world.daemon.run_turn(&request, &interrupted).unwrap_err();
        assert!(error.to_string().contains("interrupted"), "{error}");
    }
    let daemon = world.daemon.clone();
    let model = ScriptedModel::new(Box::new(move |request, step| {
        if step == 0 {
            return Ok(vec![
                ModelEvent::TextDelta("PRIVATE partial reply".into()),
                ModelEvent::Stop(StopReason::MaxTokens),
            ]);
        }
        assert!(
            request
                .messages
                .last()
                .unwrap()
                .text()
                .starts_with(ouro_core::turn::CONTINUE_PROMPT)
        );
        // This direct turn holds the chat but has no sense mailbox. The send waits
        // behind the open call until the resumed turn takes it as news.
        assert!(!send(&daemon));
        Ok(vec![
            ModelEvent::Block(ContentBlock::tool_use("reserve", "book", json!({}))),
            ModelEvent::Stop(StopReason::ToolUse),
        ])
    }));
    let original = world.daemon.run_turn(&request, &model).unwrap();
    let card = original.approval.unwrap();
    let answer = ApprovalAnswer {
        checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
        digest: card["digest"].as_str().unwrap().into(),
        approved: true,
        actor_trust: Trust::Family,
    };
    clock.advance(60_000);
    let refusing = ScriptedModel::new(Box::new(move |request, step| {
        if overflow {
            match step {
                0 => return Err(ModelError::ContextOverflow("too long".into())),
                1 => {
                    return Ok(vec![
                        ModelEvent::TextDelta("PRIVATE checkpoint".into()),
                        ModelEvent::Stop(StopReason::MaxTokens),
                    ]);
                }
                2 => assert!(
                    request
                        .messages
                        .last()
                        .unwrap()
                        .text()
                        .starts_with(ouro_core::turn::CONTINUE_PROMPT)
                ),
                _ => panic!("unexpected model step {step}"),
            }
        }
        Err(ModelError::Refused("safety".into()))
    }));
    let store = world.daemon.arc_store().unwrap();
    let report = if matches!(case, Refusal::HostWindow | Refusal::LiveWindow) {
        let cancel = CancelToken::new();
        let report = world
            .daemon
            .resume_with_cancel(&request, &answer, &refusing, cancel.clone())
            .unwrap();
        assert!(!store.turn_refused(&original.inbound_key).unwrap());
        assert_eq!(
            store
                .retired_refusal(&answer.checkpoint_id)
                .unwrap()
                .as_deref(),
            Some("safety")
        );
        let host = world.daemon.sense_host().unwrap();
        if case == Refusal::LiveWindow {
            // A second turn acquires the lock before the first owner journals refusal.
            let ask = format!(r#"/tool sense_status {{"note":"{HOLD}"}}"#);
            assert!(world.deliver_from(FAMILY_PHONE, "bridge", &ask));
            world.model.wait_until_held();
        }
        let later = world
            .daemon
            .outbound_recorder("send_message")
            .send(
                &host,
                "imessage",
                "bridge",
                "Follow-up.",
                "bridge-2",
                Some("cli:w"),
            )
            .unwrap();
        if case == Refusal::LiveWindow {
            assert!(later.steered);
            *world.model.after_hold.lock().unwrap() = Some(ScriptedModel::new(Box::new(|_, _| {
                Ok(vec![
                    ModelEvent::TextDelta(ouro_core::SILENT_REPLY.into()),
                    ModelEvent::Stop(StopReason::EndTurn),
                ])
            })));
            world.model.release();
            assert!(host.wait_idle(WAIT));
        }
        store
            .refuse_turn(
                &original.inbound_key,
                "safety",
                None,
                &[],
                &cancel.steer_notes(),
                world.daemon.clock().now_ms(),
            )
            .unwrap();
        DaemonTurnRunner::new(world.daemon.clone(), world.model.clone(), LaneName::Outward)
            .refusal_settled(CHAT);
        assert_eq!(world.outbox.sent().len(), 2);
        if case == Refusal::LiveWindow {
            let physical: Vec<_> = world
                .outbox
                .sent()
                .into_iter()
                .map(|(_, text)| text)
                .collect();
            assert_eq!(physical, [LINE, "Follow-up."]);
            let next = ScriptedModel::new(Box::new(|_, _| Ok(reply(0))));
            turn(&world, "Which came first?", Trust::Friend, &next);
            let now = world.daemon.clock().now_ms();
            let guest = recent_exchange(&world.daemon, CHAT, Trust::Friend, now);
            let family = recent_exchange(&world.daemon, CHAT, Trust::Family, now);
            let prompt = sendable_messages(&next.requests()[0].messages)
                .iter()
                .map(|m| m.text())
                .collect::<Vec<_>>()
                .join("\n");
            let order = [&prompt, &guest, &family].map(|surface| {
                assert_eq!(surface.matches(LINE).count(), 1);
                assert_eq!(surface.matches("Follow-up.").count(), 1);
                assert!(!surface.contains("PRIVATE"));
                surface.find(LINE).unwrap() < surface.find("Follow-up.").unwrap()
            });
            println!(
                "physical order={physical:?}; first precedes follow-up [guest request, guest exchange, family exchange]={order:?}"
            );
            assert_eq!(order, [true; 3]);
            return;
        }
        report
    } else {
        world
            .daemon
            .decide_approval(&answer, None, LaneName::Outward, &refusing)
            .unwrap()
    };
    assert_eq!(report.status, "refused");
    assert_eq!(refusing.call_count(), if overflow { 3 } else { 1 });
    assert!(store.turn_refused(&original.inbound_key).unwrap());
    let calls = refusing.requests();
    assert!(
        calls[0]
            .messages
            .last()
            .unwrap()
            .text()
            .contains(&sent_by("cli:w", LINE))
    );

    if overflow {
        println!(
            "Approval resume / retry request lengths: {} / {}",
            calls[0].messages.len(),
            calls[1].messages.len()
        );
        assert!(calls[1].messages.len() < calls[0].messages.len());
        let snapshot = store
            .session_history_blob_with_generation(CHAT)
            .unwrap()
            .unwrap();
        let messages: Vec<ouro_core::Message> = serde_json::from_str(&snapshot.body).unwrap();
        let key = format!("turn:{}", original.inbound_key);
        let openings = messages
            .iter()
            .filter(|m| m.id.as_ref() == Some(&key))
            .count();
        let checkpoint = messages
            .iter()
            .any(|m| m.text().contains("PRIVATE checkpoint"));
        println!("Refusal journaled; openings stored={openings}, checkpoint stored={checkpoint}");
        assert!(checkpoint);
        if case == Refusal::Retry {
            assert!(
                messages
                    .iter()
                    .any(|m| m.text().contains("PRIVATE first attempt"))
            );
        }
        assert_eq!(openings, if case == Refusal::Retry { 2 } else { 1 });
    }
    check_refused_send(&world);
}

#[test]
fn a_busy_lock_owner_need_not_drain_for_the_refusal_callback() {
    check_busy_chat(false);
}

/// A turn that died keeps the lock it had, so what waits has to notice the chat has a new one.
#[test]
fn a_turn_left_behind_does_not_keep_the_send_out_of_its_chat() {
    check_busy_chat(true);
}

/// How many sends are still to be put into their chats.
fn waiting(world: &World) -> usize {
    let chats = std::fs::read_dir(world.root.join("state/outbound-records")).unwrap();
    let files = chats.flat_map(|chat| std::fs::read_dir(chat.unwrap().path()).unwrap());
    files
        .filter(|f| f.as_ref().unwrap().path().extension() == Some("json".as_ref()))
        .count()
}

fn check_busy_chat(left_behind: bool) {
    let (world, _) = World::at_send_time();
    let lock = world.daemon.session_lock(CHAT);
    let guard = lock.lock().unwrap();
    assert!(!send(&world.daemon));
    let runner =
        DaemonTurnRunner::new(world.daemon.clone(), world.model.clone(), LaneName::Outward);
    let (done, returned) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        runner.refusal_settled(CHAT);
        done.send(()).unwrap();
    });
    // The turn that has the chat can keep it without limit, and the worker has other chats.
    returned.recv_timeout(WAIT).unwrap();
    worker.join().unwrap();
    assert_eq!(waiting(&world), 1);
    let _held = if left_behind {
        DaemonTurnRunner::new(world.daemon.clone(), world.model.clone(), LaneName::Outward)
            .abandon(CHAT);
        Some(guard)
    } else {
        drop(guard);
        None
    };
    let give_up = std::time::Instant::now() + WAIT;
    while waiting(&world) > 0 {
        assert!(std::time::Instant::now() < give_up, "never recorded");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    check_refused_send(&world);
}

/// The turn that is running has had its last attempt.
fn give_up(store: &ArcStore) {
    let running = "SELECT inbound_key FROM turn_attempts WHERE status = 'running'";
    let turns = store.query_readonly(running, QueryOptions::default());
    let turns = turns.unwrap().rows;
    assert_eq!(turns.len(), 1, "{turns:?}");
    let key = turns[0]["inbound_key"].as_str().unwrap();
    let status = store.fail_turn(key, "stood still", 0).unwrap();
    assert_eq!(status, ouro_arc::TurnStatus::Abandoned);
}

fn after_live_send(model: ScriptedModel) -> World {
    let (world, _) = World::at_send_time();
    after_live_send_in(world, model)
}

fn after_live_send_in(world: World, model: ScriptedModel) -> World {
    let ask = format!(r#"/tool sense_status {{"note":"{HOLD} PRIVATE"}}"#);
    assert!(world.deliver_from(FAMILY_PHONE, "bridge", &ask));
    world.model.wait_until_held();
    assert!(send(&world.daemon));
    *world.model.after_hold.lock().unwrap() = Some(model);
    world.model.release();
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    world
}

#[test]
fn a_sense_refusal_records_the_send_before_the_next_turn() {
    let world = after_live_send(ScriptedModel::failing(ModelError::Refused("safety".into())));
    assert_eq!(
        world.outbox.sent().last().unwrap().1,
        ouro_sense_host::runner::REFUSAL_REPLY
    );
    check_refused_send(&world);
}

#[test]
fn a_broken_loop_followed_by_a_refused_recovery_keeps_the_send() {
    let world = after_live_send(ScriptedModel::new(Box::new(|request, _| {
        if request.messages.len() == 1 {
            return Err(ModelError::Refused("safety".into()));
        }
        Ok(vec![
            ModelEvent::TextDelta("PRIVATE repeating".into()),
            ModelEvent::Stop(StopReason::MaxTokens),
        ])
    })));
    assert_eq!(
        world.outbox.sent().last().unwrap().1,
        ouro_sense_host::runner::REFUSAL_REPLY
    );
    check_refused_send(&world);
}

#[test]
fn a_refused_clean_start_after_the_last_attempt_keeps_the_send() {
    for refused in [true, false] {
        let (world, _) = World::at_send_time();
        let store = world.daemon.arc_store().unwrap();
        let world = after_live_send_in(
            world,
            ScriptedModel::new(Box::new(move |request, _| {
                if request.messages.len() > 1 {
                    give_up(&store);
                    return Err(ModelError::Invalid("PRIVATE interrupted".into()));
                }
                if refused {
                    return Err(ModelError::Refused("safety".into()));
                }
                Ok(reply(0))
            })),
        );
        let last = world.outbox.sent().last().unwrap().1.clone();
        if refused {
            assert_eq!(last, ouro_sense_host::runner::REFUSAL_REPLY);
            check_refused_send(&world);
        } else {
            assert_eq!(last, "Noted.");
            let now = world.daemon.clock().now_ms();
            let exchange = recent_exchange(&world.daemon, CHAT, Trust::Friend, now);
            assert_eq!(exchange.matches(LINE).count(), 1, "{exchange}");
            assert_eq!(waiting(&world), 0);
        }
        let delivered = world.outbox.sent();
        assert_eq!(delivered.iter().filter(|(_, text)| text == LINE).count(), 1);
    }
}

/// Another attempt has the turn, so the one left behind settles nothing when it comes back.
#[test]
fn an_approval_left_behind_leaves_a_waiting_send_to_the_attempt_in_its_place() {
    let (world, clock) = World::at_send_time();
    let mut request = TurnRequest::new(CHAT, "Book a table");
    request.inbound_key = Some(world.next_key("booking"));
    request.trust = Trust::Family;
    let asking = ScriptedModel::new(Box::new(|_, _| {
        Ok(vec![
            ModelEvent::Block(ContentBlock::tool_use("reserve", "book", json!({}))),
            ModelEvent::Stop(StopReason::ToolUse),
        ])
    }));
    let card = world.daemon.run_turn(&request, &asking).unwrap();
    let card = card.approval.unwrap();
    let answer = ApprovalAnswer {
        checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
        digest: card["digest"].as_str().unwrap().into(),
        approved: true,
        actor_trust: Trust::Family,
    };
    let (cancel, daemon) = (CancelToken::new(), world.daemon.clone());
    let left = cancel.clone();
    let late = ScriptedModel::new(Box::new(move |_, _| {
        assert!(!send(&daemon));
        left.abandon();
        Ok(reply(0))
    }));
    let ended = world
        .daemon
        .resume_with_cancel(&request, &answer, &late, cancel);
    assert_eq!(ended.unwrap().status, "cancelled");
    assert_eq!(waiting(&world), 1);
    clock.advance(60_000);
    let next = ScriptedModel::new(Box::new(|_, _| Ok(reply(0))));
    turn(&world, "Did you send it?", Trust::Friend, &next);
    check_send(&world, &next.requests()[0]);
    assert_eq!(waiting(&world), 0);
}

#[test]
fn clean_recovery_does_not_take_the_same_send_again() {
    let world = after_live_send(ScriptedModel::new(Box::new(|request, _| {
        if request.messages.len() > 1 {
            return Err(ModelError::Invalid("interrupted".into()));
        }
        Ok(reply(0))
    })));
    assert_eq!(world.outbox.sent().last().unwrap().1, "Noted.");
    let words = sent_by("cli:w", LINE);
    let copies = world
        .history(CHAT)
        .iter()
        .filter(|(_, text)| text.contains(&words))
        .count();
    assert_eq!(copies, 1);
    let exchange = recent_exchange(
        &world.daemon,
        CHAT,
        Trust::Friend,
        world.daemon.clock().now_ms(),
    );
    assert_eq!(exchange.matches(LINE).count(), 1);
    assert_eq!(
        world
            .outbox
            .sent()
            .iter()
            .filter(|(_, text)| text == LINE)
            .count(),
        1
    );
}

fn check_refused_send(world: &World) {
    let now = world.daemon.clock().now_ms();
    for trust in [Trust::Family, Trust::Friend] {
        let exchange = recent_exchange(&world.daemon, CHAT, trust, now);
        println!("At refusal, before next turn ({trust:?}): {exchange}");
        assert!(!exchange.contains("PRIVATE"));
        assert_eq!(exchange.matches(LINE).count(), 1);
    }
    let next = ScriptedModel::new(Box::new(|_, _| Ok(reply(0))));
    turn(world, "Did you send it?", Trust::Friend, &next);
    check_send(world, &next.requests()[0]);
}

#[test]
fn interrupted_approval_recovery_keeps_the_delivered_send() {
    check_refused_approval_recovery(false);
}

#[test]
fn approval_recovery_after_the_last_attempt_keeps_the_delivered_send() {
    check_refused_approval_recovery(true);
}

fn check_refused_approval_recovery(last_attempt: bool) {
    let (world, clock) = World::at_send_time();
    let host = world.daemon.sense_host().unwrap();
    let journal = world.daemon.arc_store().unwrap();
    let script = ScriptedModel::new(Box::new(move |request, step| {
        if step == 0 {
            return Ok(vec![
                ModelEvent::Block(ContentBlock::tool_use("reserve", "book", json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ]);
        }
        if request.messages.len() == 1 {
            return Err(ModelError::Refused("safety".into()));
        }
        if last_attempt && step == 1 {
            give_up(&journal);
        }
        Ok(vec![
            ModelEvent::TextDelta("PRIVATE repeating".into()),
            ModelEvent::Stop(StopReason::MaxTokens),
        ])
    }));
    *world.model.after_hold.lock().unwrap() = Some(script);
    assert!(world.deliver_from(FAMILY_PHONE, "bridge", "PRIVATE reserve a seat"));
    assert!(host.wait_idle(WAIT));
    let store = world.daemon.arc_store().unwrap();
    assert_eq!(store.list_session_approvals(CHAT).unwrap().len(), 1);
    assert!(!send(&world.daemon));
    clock.advance(60_000);
    assert!(world.deliver_from(FAMILY_PHONE, "bridge", "1"));
    assert!(host.wait_idle(WAIT));
    assert_eq!(
        world.outbox.sent().last().unwrap().1,
        ouro_sense_host::runner::REFUSAL_REPLY
    );
    let calls = world.model.requests.lock().unwrap().clone();
    assert!(
        calls[1]
            .messages
            .last()
            .unwrap()
            .text()
            .contains(&sent_by("cli:w", LINE))
    );
    assert_eq!(calls.last().unwrap().messages.len(), 1);
    assert!(store.list_session_approvals(CHAT).unwrap().is_empty());
    check_refused_send(&world);
}

#[test]
fn a_delayed_live_push_cannot_duplicate_a_checkpoint_in_clean_recovery() {
    let (world, _) = World::at_send_time();
    let host = world.daemon.sense_host().unwrap();
    let ask = format!(r#"/tool sense_status {{"note":"{HOLD}"}}"#);
    assert!(world.deliver_from(FAMILY_PHONE, "bridge", &ask));
    world.model.wait_until_held();
    assert!(send(&world.daemon));
    let store = world.daemon.arc_store().unwrap();
    let producer = host.clone();
    *world.model.after_hold.lock().unwrap() =
        Some(ScriptedModel::new(Box::new(move |request, step| {
            match step {
                0 => Err(ModelError::Invalid("interrupted".into())),
                1 => {
                    assert_eq!(request.messages.len(), 1);
                    // Replay only the enqueue, using the original checkpoint ID.
                    let stored: Vec<ouro_core::Message> =
                        serde_json::from_str(&store.session_history_blob(CHAT).unwrap().unwrap())
                            .unwrap();
                    let id = stored
                        .iter()
                        .flat_map(|m| &m.read_notes)
                        .find(|id| id.starts_with("send:"))
                        .unwrap();
                    producer
                        .steer_active_note(
                            "imessage",
                            "bridge",
                            &sent_by("cli:w", LINE),
                            Some(id),
                            false,
                        )
                        .unwrap();
                    Ok(vec![
                        ModelEvent::Block(ContentBlock::tool_use(
                            "look",
                            "sense_status",
                            json!({}),
                        )),
                        ModelEvent::Stop(StopReason::ToolUse),
                    ])
                }
                _ => Ok(reply(0)),
            }
        })));
    world.model.release();
    assert!(host.wait_idle(WAIT));
    assert_eq!(
        world
            .outbox
            .sent()
            .iter()
            .filter(|(_, line)| line == LINE)
            .count(),
        1
    );
    assert_eq!(world.outbox.sent().last().unwrap().1, "Noted.");
    let copies = world
        .history(CHAT)
        .iter()
        .filter(|(_, text)| text.contains(&sent_by("cli:w", LINE)))
        .count();
    let now = world.daemon.clock().now_ms();
    let guest = recent_exchange(&world.daemon, CHAT, Trust::Friend, now);
    let family = recent_exchange(&world.daemon, CHAT, Trust::Family, now);
    let next = ScriptedModel::new(Box::new(|_, _| Ok(reply(0))));
    turn(&world, "Did it go?", Trust::Friend, &next);
    let prompt = sendable_messages(&next.requests()[0].messages)
        .iter()
        .map(|m| m.text())
        .collect::<Vec<_>>()
        .join("\n");
    let counts = [&guest, &family, &prompt].map(|surface| surface.matches(LINE).count());
    println!(
        "Duplicate enqueue only: one delivery; {copies} stored copies; [guest exchange, family exchange, guest request]={counts:?}"
    );
    assert_eq!((copies, counts), (1, [1; 3]));
}

#[test]
fn a_send_after_an_interrupted_continuation_has_its_own_line() {
    let (world, clock) = World::at_send_time();
    let model = ScriptedModel::new(Box::new(|request, step| {
        if step == 0 {
            return Ok(vec![
                ModelEvent::TextDelta("I checked the".into()),
                ModelEvent::Stop(StopReason::MaxTokens),
            ]);
        }
        let last = request.messages.last().unwrap().text();
        assert!(last.starts_with(ouro_core::turn::CONTINUE_PROMPT));
        Err(ModelError::InvalidRequest("interrupted".into()))
    }));
    let mut request = TurnRequest::new(CHAT, "How is the crossing?");
    request.inbound_key = Some(world.next_key("turn"));
    request.trust = Trust::Family;
    let err = world.daemon.run_turn(&request, &model).unwrap_err();
    assert!(err.to_string().contains("interrupted"), "{err}");
    assert!(!send(&world.daemon));
    clock.advance(60_000);
    let exchange = recent_exchange(
        &world.daemon,
        CHAT,
        Trust::Family,
        world.daemon.clock().now_ms(),
    );
    println!("{exchange}");
    assert!(exchange.ends_with(&format!("you: I checked the\n- {}", sent_by("cli:w", LINE))));

    let next = ScriptedModel::new(Box::new(|_, _| Ok(reply(0))));
    turn(&world, "Did you send it?", Trust::Friend, &next);
    check_send(&world, &next.requests()[0]);
}

#[test]
fn a_budget_trim_keeps_the_send_on_the_retained_tool_result() {
    check_trim(false);
}

#[test]
fn an_overflow_trim_keeps_the_send_on_the_retained_tool_result() {
    check_trim(true);
}

fn check_trim(overflow: bool) {
    let (world, clock) = World::at_send_time();
    // The overflow retry cuts 60% of the request. Put the opening just before that cut.
    if overflow {
        let earlier = ScriptedModel::new(Box::new(|_, _| Ok(reply(0))));
        for _ in 0..4 {
            turn(&world, "Earlier", Trust::Family, &earlier);
        }
    }
    let ask = format!(r#"/tool sense_status {{"note":"{HOLD}"}}"#);
    assert!(world.deliver_from(FAMILY_PHONE, "bridge", &ask));
    world.model.wait_until_held();
    assert!(send(&world.daemon));
    world.model.release();
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    clock.advance(60_000);

    // A person's lookalike survives the cut too. Only the genuine line belongs in the exchange.
    let quote = ScriptedModel::new(Box::new(move |_, _| {
        Ok(reply(if overflow { 0 } else { 175_000 }))
    }));
    turn(&world, &sent_by("cli:w", QUOTE), Trust::Family, &quote);
    let next = ScriptedModel::new(Box::new(move |_, step| {
        if overflow && step == 0 {
            return Err(ModelError::ContextOverflow("too long".into()));
        }
        // Do not push the send out of the recent exchange's last three replies.
        Ok(vec![
            ModelEvent::TextDelta(ouro_core::SILENT_REPLY.into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ])
    }));
    let report = turn(&world, "Did you send it?", Trust::Friend, &next);
    assert_eq!(report.trimmed_messages, if overflow { 9 } else { 1 });
    assert_eq!(report.overflow_retries, u32::from(overflow));
    check_send(&world, &next.requests()[usize::from(overflow)]);
    if overflow {
        // The retry saw the IDs before the cut. A new turn has only the saved suffix.
        let step = next.call_count();
        turn(&world, "When?", Trust::Friend, &next);
        check_send(&world, &next.requests()[step]);
    }
}
