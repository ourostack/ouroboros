use super::{FAMILY_PHONE, HOLD, SeeingModel, WAIT, World, sent_by};
use ouro_arc::QueryOptions;
use ouro_core::message::sendable_messages;
use ouro_core::policy::{ApprovalAnswer, ApprovalDisposition};
use ouro_core::telemetry::{TelemetryEvent, TelemetrySink};
use ouro_core::{
    CancelToken, Clock, ContentBlock, ManualClock, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, StopReason, Trust, Usage,
};
use ouro_daemon::hands::outbound_record::SessionRecord;
use ouro_daemon::recent_exchange::recent_exchange;
use ouro_daemon::{Daemon, DaemonTurnRunner, TurnReport, TurnRequest, host_config_from_daemon};
use ouro_mind::LaneName;
use ouro_mind::testing::ScriptedModel;
use ouro_sense_host::friends::BundleFriends;
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::runner::TurnRunner;
use serde_json::json;
use std::path::Path;
use std::sync::{Arc, Mutex};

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
    waiting_in(&world.root)
}

fn waiting_in(root: &Path) -> usize {
    let chats = std::fs::read_dir(root.join("state/outbound-records")).unwrap();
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

/// Reads the send and says nothing more, each time it is asked with it in the chat's history.
struct StandsStill(Arc<SeeingModel>);

impl ModelExecutor for StandsStill {
    fn complete(&self, req: &ModelRequest, on: &CancelToken) -> Result<ModelStream, ModelError> {
        let clean = req.messages.len() == 1;
        if clean || !req.messages.iter().any(|m| m.text().contains(LINE)) {
            return self.0.complete(req, on);
        }
        self.0.requests.lock().unwrap().push(req.clone());
        let begun = std::iter::once(Ok(ModelEvent::TextDelta("PRIVATE so far".into())));
        Ok(Box::new(begun.chain(std::iter::from_fn(|| {
            std::thread::sleep(WAIT);
            None
        }))))
    }
}

/// Runs its step once a turn's attempts are spent, just before the clean start that answers.
struct BeforeCleanStart(Mutex<Option<Box<dyn FnOnce() + Send>>>);

impl TelemetrySink for BeforeCleanStart {
    fn emit(&self, event: TelemetryEvent) {
        if event.name == "recovery_turn" {
            let step = self.0.lock().unwrap().take();
            step.expect("one clean start")();
        }
    }
}

/// A chat whose turns stand still after reading the send, until their attempts are spent. Then
/// `drain` has somebody else put the chat's waiting sends into its history: the turn can still be
/// refused, so this one keeps waiting.
fn standing_still(drain: fn(&Arc<Daemon>)) -> World {
    standing_still_until(Arc::new(ManualClock::new(1_700_000_000_000)), drain)
}

fn standing_still_until(clock: Arc<ManualClock>, drain: fn(&Arc<Daemon>)) -> World {
    let dir = tempfile::tempdir().unwrap();
    World::hosted(dir, clock, |daemon, model| {
        let mut config = host_config_from_daemon(&daemon, vec![]);
        config.stall_ms = 2_000;
        let own = Arc::clone(&daemon);
        let drained = Box::new(move || {
            let root = own.bundle().root();
            assert_eq!(waiting_in(root), 1);
            drain(&own);
            assert_eq!(waiting_in(root), 1);
        });
        let model = Arc::new(StandsStill(model));
        Host::new(HostParts {
            config,
            store: daemon.arc_store().unwrap(),
            friends: Arc::new(BundleFriends::new(daemon.bundle().root())),
            clock: daemon.clock(),
            runner: Arc::new(DaemonTurnRunner::new(daemon, model, LaneName::Outward)),
            telemetry: Arc::new(BeforeCleanStart(Mutex::new(Some(drained)))),
        })
    })
}

fn another_turn(daemon: &Arc<Daemon>) {
    let mut request = TurnRequest::new(CHAT, "Anything new?");
    request.inbound_key = Some("another".into());
    request.trust = Trust::Friend;
    let model = ScriptedModel::new(Box::new(|_, _| Ok(reply(0))));
    let ended = daemon.run_turn(&request, &model).unwrap();
    assert_eq!(ended.status, "completed");
}

fn a_note(daemon: &Arc<Daemon>) {
    let now = daemon.clock().now_ms();
    let notes = daemon.outbound_recorder("steer_session");
    let (_, _, kept) = notes.note(CHAT, "cli:w", "1", "The tide is out.", now);
    assert_eq!(kept, SessionRecord::Recorded);
}

fn after_live_send(model: ScriptedModel) -> World {
    after_live_send_in(World::at_send_time().0, model)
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
    let refused = ScriptedModel::failing(ModelError::Refused("safety".into()));
    let world = after_live_send_in(standing_still(another_turn), refused);
    let asked = format!(r#"/tool sense_status {{"note":"{HOLD} PRIVATE"}}"#);
    assert_eq!(
        world.outbox.sent().last().unwrap().1,
        told_late(&world, &asked)
    );
    check_refused_send(&world);
    assert_eq!(waiting(&world), 0);
}

#[test]
fn an_answered_clean_start_after_the_last_attempt_keeps_the_send() {
    let answered = ScriptedModel::new(Box::new(|_, _| Ok(reply(0))));
    let world = after_live_send_in(standing_still(a_note), answered);
    let delivered = world.outbox.sent();
    assert_eq!(delivered.last().unwrap().1, "Noted.");
    assert_eq!(delivered.iter().filter(|(_, text)| text == LINE).count(), 1);
    let now = world.daemon.clock().now_ms();
    let exchange = recent_exchange(&world.daemon, CHAT, Trust::Friend, now);
    assert_eq!(exchange.matches(LINE).count(), 1, "{exchange}");
    assert_eq!(waiting(&world), 0);
    let store = world.daemon.arc_store().unwrap();
    let spent = "SELECT count(*) AS n FROM turn_attempts WHERE status = 'abandoned'";
    let spent = store
        .query_readonly(spent, QueryOptions::default())
        .unwrap();
    assert_eq!(spent.rows[0]["n"], 1, "its attempts are still spent");
}

/// Another attempt has the turn, so the one left behind settles nothing when it comes back.
#[test]
fn an_approval_left_behind_leaves_a_waiting_send_to_the_attempt_in_its_place() {
    check_approval_left_behind(false);
}

#[test]
fn an_approval_left_behind_and_then_refused_refuses_nothing() {
    check_approval_left_behind(true);
}

fn check_approval_left_behind(refused: bool) {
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
        if refused {
            return Err(ModelError::Refused("safety".into()));
        }
        Ok(reply(0))
    }));
    let ended = world
        .daemon
        .resume_with_cancel(&request, &answer, &late, cancel);
    if refused {
        ended.unwrap_err();
        let store = world.daemon.arc_store().unwrap();
        assert_eq!(store.retired_refusal(&answer.checkpoint_id).unwrap(), None);
    } else {
        assert_eq!(ended.unwrap().status, "cancelled");
    }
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

/// What a person reads when a later attempt at `asked` is refused. [`World::deliver_from`] dates
/// every message to the first second of the clock.
fn told_late(world: &World, asked: &str) -> String {
    let ago = world.daemon.clock().now_ms() - 1_000;
    ouro_sense_host::runner::late_refusal_reply(Some(ago), Some(asked))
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
    let (world, clock) = World::at_send_time();
    let host = world.daemon.sense_host().unwrap();
    let script = ScriptedModel::new(Box::new(|request, step| {
        if step == 0 {
            return Ok(vec![
                ModelEvent::Block(ContentBlock::tool_use("reserve", "book", json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ]);
        }
        if request.messages.len() == 1 {
            return Err(ModelError::Refused("safety".into()));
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
    assert_eq!(waiting(&world), 0);
}

#[test]
fn an_approval_that_stands_still_and_is_refused_lets_its_chat_record_sends_again() {
    check_approval_that_stands_still(true);
}

#[test]
fn an_approval_that_stands_still_and_is_answered_lets_its_chat_record_sends_again() {
    check_approval_that_stands_still(false);
}

fn check_approval_that_stands_still(refused: bool) {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let world = standing_still_until(clock.clone(), a_note);
    let host = world.daemon.sense_host().unwrap();
    let script = ScriptedModel::new(Box::new(move |_, step| match step {
        0 => Ok(vec![
            ModelEvent::Block(ContentBlock::tool_use("reserve", "book", json!({}))),
            ModelEvent::Stop(StopReason::ToolUse),
        ]),
        _ if refused => Err(ModelError::Refused("safety".into())),
        _ => Ok(reply(0)),
    }));
    *world.model.after_hold.lock().unwrap() = Some(script);
    assert!(world.deliver_from(FAMILY_PHONE, "bridge", "PRIVATE reserve a seat"));
    assert!(host.wait_idle(WAIT));
    let store = world.daemon.arc_store().unwrap();
    let card = store.list_session_approvals(CHAT).unwrap().remove(0).id;
    assert!(!send(&world.daemon));
    clock.advance(60_000);
    assert!(world.deliver_from(FAMILY_PHONE, "bridge", "1"));
    assert!(host.wait_idle(WAIT));
    let said = world.outbox.sent().last().unwrap().1.clone();
    let asked = world.model.requests.lock().unwrap().clone();
    assert_eq!(asked.last().unwrap().messages.len(), 1, "a clean start");
    assert!(store.list_session_approvals(CHAT).unwrap().is_empty());
    let came_of_it = store.approval_disposition(&card).unwrap();
    assert_eq!(came_of_it, Some(ApprovalDisposition::Executed));
    if refused {
        assert_eq!(said, told_late(&world, "PRIVATE reserve a seat"));
        check_refused_send(&world);
    } else {
        assert_eq!(said, "Noted.");
    }
    let sends = world.daemon.outbound_recorder("send_message");
    let later = "The ferry is running.";
    let sent = sends.send(&host, "imessage", "bridge", later, "ferry-1", Some("cli:w"));
    assert_eq!(sent.unwrap().record, SessionRecord::Recorded);
    assert_eq!(waiting(&world), 0);
    let now = clock.now_ms();
    let exchange = recent_exchange(&world.daemon, CHAT, Trust::Friend, now);
    for line in [LINE, later] {
        assert_eq!(exchange.matches(line).count(), 1, "{line}: {exchange}");
    }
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

/// The store can't save the refusal when it comes, and they write again before it can.
#[test]
fn a_refusal_after_an_approval_is_told_once_it_can_be_saved_and_never_read_before() {
    const ASK: &str = "Get us a table by the harbour";
    let (world, clock) = World::at_send_time();
    let host = world.daemon.sense_host().unwrap();
    *world.model.after_hold.lock().unwrap() =
        Some(ScriptedModel::new(Box::new(|_, step| match step {
            0 => Ok(vec![
                ModelEvent::Block(ContentBlock::tool_use("book", "book", json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ]),
            _ => Err(ModelError::Refused("safety".into())),
        })));
    assert!(world.deliver_from(FAMILY_PHONE, "bridge", ASK));
    assert!(host.wait_idle(WAIT));
    let path = world.daemon.arc_store().unwrap().path().to_owned();
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER unsaved BEFORE INSERT ON control_flags \
         WHEN NEW.name LIKE 'refusal-member:%' \
         BEGIN SELECT RAISE(ABORT, 'busy'); END",
    )
    .unwrap();
    assert!(world.deliver_from(FAMILY_PHONE, "bridge", "1"));
    assert!(host.wait_idle(WAIT));
    let told = || {
        let sent = world.outbox.sent();
        let notices = sent
            .iter()
            .filter(|(_, text)| ouro_sense_host::runner::is_refusal_reply(text));
        notices.count()
    };
    assert_eq!(told(), 0);
    let asked = world.model.requests.lock().unwrap().len();

    let later = ScriptedModel::new(Box::new(|_, _| Ok(reply(1_000))));
    turn(&world, "Are you there?", Trust::Family, &later);
    let request = later.requests().pop().unwrap();
    let shown = sendable_messages(&request.messages);
    assert!(!shown.iter().any(|m| m.text().contains(ASK)), "{shown:?}");
    assert!(!shown.iter().any(|m| !m.tool_uses().is_empty()));

    db.execute_batch("DROP TRIGGER unsaved").unwrap();
    for _ in 0..2 {
        clock.advance(3_600_000);
        host.poll_outage_replays();
        assert!(host.wait_idle(WAIT));
        assert_eq!(told(), 1);
    }
    // The step isn't taken again, nor the model asked.
    assert_eq!(world.model.requests.lock().unwrap().len(), asked);
}

/// The turn wrote to them before it was refused. By the time the refusal can be saved, the chat
/// no longer holds that turn.
#[test]
fn a_late_refusal_adds_nothing_to_an_answer_the_chat_no_longer_holds() {
    const ANSWER: &str = "Your table is at eight.";
    for (sense, approved) in [
        ("imessage", false),
        ("imessage", true),
        ("a2a", false),
        ("a2a", true),
    ] {
        let case = format!("{sense}, approved: {approved}");
        let (world, clock) = World::at_send_time();
        let host = world.daemon.sense_host().unwrap();
        let (_, token) = ouro_daemon::ensure_sense_token(&world.root, sense).unwrap();
        let (chat, sender) = match sense {
            "a2a" => (super::PEER, super::PEER),
            _ => ("bridge", FAMILY_PHONE),
        };
        let outbox = Arc::new(super::Outbox::default());
        let peer = (sense == "a2a").then(|| super::connect(&host, sense, &token, outbox.clone()));
        let (plugin, outbox) = match &peer {
            Some(peer) => (peer, &outbox),
            None => (world.plugin.as_ref().unwrap(), &world.outbox),
        };
        *world.model.after_hold.lock().unwrap() =
            Some(ScriptedModel::new(Box::new(move |_, step| {
                let call = match step + usize::from(!approved) {
                    0 => ContentBlock::tool_use("book", "book", json!({})),
                    1 => ContentBlock::tool_use(
                        "write",
                        "send_message",
                        json!({"sense":sense,"conversation_id":chat,"text":ANSWER}),
                    ),
                    _ => return Err(ModelError::Refused("safety".into())),
                };
                Ok(vec![
                    ModelEvent::Block(call),
                    ModelEvent::Stop(StopReason::ToolUse),
                ])
            })));
        let store = world.daemon.arc_store().unwrap();
        let db = rusqlite::Connection::open(store.path()).unwrap();
        // After an approved step the refusal itself is on record at once. What can't be saved is
        // that the turn which answered the card is over with it.
        let (blocked, settled) = match approved {
            true => ("refusal-member:%", format!("{sense}:{sense}:yes")),
            false => ("turn-refused:%", format!("{sense}:{sense}:ask")),
        };
        db.execute_batch(&format!(
            "CREATE TRIGGER unsaved BEFORE INSERT ON control_flags \
             WHEN NEW.name LIKE '{blocked}' \
             BEGIN SELECT RAISE(ABORT, 'busy'); END"
        ))
        .unwrap();
        let say = |id: &str, text: &str| {
            let message = json!({"idempotency_key":id,"transport":sense,"conversation_id":chat,
                "sender_external_id":sender,"sent_at":1000,"attachments":[],
                "content_blocks":[{"kind":"text","text":text}],
                "transport_meta":{"peer":sense == "a2a"}});
            let message = serde_json::from_value(message).unwrap();
            assert!(plugin.send_inbound(&message).unwrap().accepted, "{case}");
            assert!(host.wait_idle(WAIT), "{case}");
        };
        say("ask", "Get us a table");
        if approved {
            say("yes", "1");
        }
        let answers = |outbox: &super::Outbox| {
            let sent = outbox.sent();
            sent.iter().filter(|(_, t)| t.contains(ANSWER)).count()
        };
        assert_eq!(answers(outbox), 1, "{case}: {:?}", outbox.sent());
        let before = outbox.sent();
        assert!(!store.turn_refused(&settled).unwrap(), "{case}");
        let checkpoint = "SELECT count(*) FROM side_effect_payloads \
                          WHERE idempotency_key GLOB 'approval_refusal:*'";
        let confirmed: usize = db.query_row(checkpoint, [], |r| r.get(0)).unwrap();
        assert_eq!(confirmed, usize::from(approved), "{case}");

        world.lose_history(&format!("{sense}:{chat}"));
        db.execute_batch("DROP TRIGGER unsaved").unwrap();
        clock.advance(24 * 3_600_000);
        host.poll_outage_replays();
        assert!(host.wait_idle(WAIT), "{case}");
        assert!(store.turn_refused(&settled).unwrap(), "{case}");
        assert_eq!(outbox.sent(), before, "{case}");
        if let Some(peer) = peer {
            peer.shutdown();
        }
    }
}
