use super::{FAMILY_PHONE, GUEST_PHONE, HOLD, SeeingModel, WAIT, World, sent_by};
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
use ouro_sense_sdk::AttachmentRef;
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

/// About 60,000 tokens, nearly all of a chat that holds it. A cut goes on until it has left.
fn bulk() -> String {
    "harbour ".repeat(30_000)
}

/// An answer that says the request was about as large as it looks.
fn measured_reply(request: &ModelRequest) -> Vec<ModelEvent> {
    let fixed = json!([request.system, request.tools]).to_string().len() / 4;
    reply((fixed + ouro_core::message::estimate_tokens(&request.messages)) as u64)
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
fn a_turn_too_long_for_the_model_leaves_out_its_own_steps_and_stays_masked() {
    check_refused_approval(Refusal::OwnSteps);
}

#[test]
fn a_turn_too_long_behind_older_chat_leaves_out_both() {
    check_refused_approval(Refusal::OwnStepsToo);
}

#[test]
fn a_send_between_approval_retirement_and_host_settlement_cannot_erase_another() {
    check_refused_approval(Refusal::HostWindow);
}

#[test]
fn a_later_live_push_does_not_overtake_an_earlier_provisional_send() {
    check_refused_approval(Refusal::LiveWindow);
}

#[test]
fn a_trim_before_the_refusal_is_settled_keeps_the_turn_hidden_and_its_send_in_place() {
    check_refused_approval(Refusal::TrimWindow);
}

#[derive(Clone, Copy, PartialEq)]
enum Refusal {
    Direct,
    Overflow,
    Retry,
    OwnSteps,
    /// Its own steps are still too long once the older chat is left out.
    OwnStepsToo,
    HostWindow,
    LiveWindow,
    /// The live window, with a trim that takes the refused turn's opening.
    TrimWindow,
}

fn check_refused_approval(case: Refusal) {
    let (world, clock) = World::at_send_time();
    let live = matches!(case, Refusal::LiveWindow | Refusal::TrimWindow);
    let own_steps = matches!(case, Refusal::OwnSteps | Refusal::OwnStepsToo);
    let overflow = own_steps || matches!(case, Refusal::Overflow | Refusal::Retry);
    let overflows = 1 + usize::from(case == Refusal::OwnStepsToo);
    if overflow {
        // In the retry case the overflow cut lands just after the first opening.
        let earlier = ScriptedModel::new(Box::new(|_, _| Ok(reply(0))));
        let turns = match case {
            Refusal::Retry => 5,
            Refusal::OwnSteps => 0,
            _ => 1,
        };
        for _ in 0..turns {
            turn(&world, "Earlier", Trust::Family, &earlier);
        }
    }
    let ask = if case == Refusal::TrimWindow {
        format!("PRIVATE booking {}", bulk())
    } else {
        "PRIVATE booking".into()
    };
    let mut request = TurnRequest::new(CHAT, &ask);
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
                n if n < overflows => {
                    return Err(ModelError::ContextOverflow("too long".into()));
                }
                n if n == overflows => {
                    return Ok(vec![
                        ModelEvent::TextDelta("PRIVATE checkpoint".into()),
                        ModelEvent::Stop(StopReason::MaxTokens),
                    ]);
                }
                n if n == overflows + 1 => assert!(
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
    let report = if live || case == Refusal::HostWindow {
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
        if case == Refusal::TrimWindow {
            let file = ouro_arc::session_file_stem(CHAT);
            let usage = format!("state/session-usage/{file}.json");
            let measure = r#"{"prompt_tokens":300000,"estimated_tokens":60000}"#;
            super::write_file(&world.root, &usage, measure);
        }
        if live {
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
        if live {
            assert!(later.steered);
            *world.model.after_hold.lock().unwrap() = Some(ScriptedModel::new(Box::new(|_, _| {
                Ok(vec![
                    ModelEvent::TextDelta(ouro_core::SILENT_REPLY.into()),
                    ModelEvent::Stop(StopReason::EndTurn),
                ])
            })));
            world.model.release();
            assert!(host.wait_idle(WAIT));
            let requests = world.model.requests.lock().unwrap();
            let shows = |text| requests[0].messages.iter().any(|m| m.text().contains(text));
            assert_eq!(shows("PRIVATE booking"), case == Refusal::LiveWindow);
            assert!(shows("PRIVATE partial reply"));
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
        if live {
            let saved = store.session_history_blob(CHAT).unwrap().unwrap();
            let saved: Vec<ouro_core::Message> = serde_json::from_str(&saved).unwrap();
            let is_send = |m: &&ouro_core::Message| m.proactive_outbound && m.text().contains(LINE);
            assert_eq!(saved.iter().filter(is_send).count(), 1);
            let seen = world.history(CHAT);
            assert!(!seen.iter().any(|(_, text)| text.contains("PRIVATE")));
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
    assert_eq!(
        refusing.call_count(),
        if overflow { overflows + 2 } else { 1 }
    );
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
        for pair in calls[..=overflows].windows(2) {
            assert!(pair[1].messages.len() < pair[0].messages.len());
        }
        // Whatever was cut, the model still has the question and the call it goes on from.
        let retried = &calls[overflows].messages;
        let partial = |m: &ouro_core::Message| m.text().contains("PRIVATE partial reply");
        assert_eq!(retried.iter().any(partial), !own_steps);
        let told = |m: &ouro_core::Message| m.text().contains("This turn's oldest steps");
        assert_eq!(retried.iter().any(told), own_steps);
        assert!(retried.iter().any(|m| m.text().contains("PRIVATE booking")));
        assert!(retried.iter().any(|m| {
            let mut blocks = m.content.iter();
            blocks.any(|b| matches!(b, ContentBlock::ToolUse { id, .. } if id == "reserve"))
        }));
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
        // A request can leave the turn's own steps out, but they stay on record.
        assert!(
            messages
                .iter()
                .any(|m| m.text().contains("PRIVATE partial reply"))
        );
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
    World::hosted(dir, clock, "imessage", |daemon, model| {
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

/// Output leaves before messages do. This call, without a path, answers with too little to leave,
/// so a trim here has to cut messages.
const LOOK: &str = "read_file";

fn after_live_send(model: ScriptedModel) -> World {
    after_live_send_in(World::at_send_time().0, model)
}

fn after_live_send_in(world: World, model: ScriptedModel) -> World {
    let ask = format!(r#"/tool {LOOK} {{"note":"{HOLD} PRIVATE"}}"#);
    after_live_send_to(world, &ask, model)
}

fn after_live_send_to(world: World, ask: &str, model: ScriptedModel) -> World {
    assert!(world.deliver_from(FAMILY_PHONE, "bridge", ask));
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
    assert_eq!(
        world.outbox.sent().last().unwrap().1,
        ouro_sense_host::runner::REFUSAL_REPLY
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
fn a_refused_replay_of_an_owed_message_keeps_the_send_its_first_turn_took() {
    // Every attempt and its clean start break, so the person is still owed an answer.
    let world = after_live_send(ScriptedModel::new(Box::new(|_, _| {
        Ok(vec![
            ModelEvent::TextDelta("PRIVATE repeating".into()),
            ModelEvent::Stop(StopReason::MaxTokens),
        ])
    })));
    let store = world.daemon.arc_store().unwrap();
    let owed = store.owed_inbound(0).unwrap().remove(0).messages.remove(0);
    let now = world.daemon.clock().now_ms();
    let exchange = recent_exchange(&world.daemon, CHAT, Trust::Family, now);
    assert_eq!(exchange.matches(LINE).count(), 1, "{exchange}");
    a_note(&world.daemon);
    // Its turn is over, so nothing is left to put the send back but the history.
    assert_eq!(waiting(&world), 0);

    // The next build answers for it under a key of its own, and that is refused.
    let replay = format!("{}next:{}", ouro_arc::OWED_REPLAY_PREFIX, owed.inbound_key);
    let event = ouro_arc::InboundEvent {
        transport: "imessage",
        idempotency_key: &replay,
        payload: &owed.payload,
    };
    store.record_inbound(&event, now).unwrap();
    store.begin_turn(&replay, 3, now).unwrap();
    let notes = CancelToken::new().steer_notes();
    let refused = store.refuse_turn(&replay, "safety", None, &[], &notes, now);
    refused.unwrap();
    DaemonTurnRunner::new(world.daemon.clone(), world.model.clone(), LaneName::Outward)
        .refusal_settled(CHAT);
    assert_eq!(waiting(&world), 0);
    check_refused_send(&world);
}

#[test]
fn a_refused_turn_stays_hidden_after_another_turn_trimmed_its_opening() {
    check_cut_turn(1, false);
}

#[test]
fn a_send_stays_in_its_place_when_another_turn_trims_the_line_that_told_of_it() {
    // Three takes the line and leaves the turn's last step. Five takes the whole turn.
    check_cut_turn(3, false);
    check_cut_turn(5, false);
}

#[test]
fn a_turn_whose_request_overflowed_still_knows_the_send_it_cut() {
    check_cut_turn(5, true);
}

/// A turn that took in a send loses its first `cut` messages to a later one, of a chat that has
/// grown too long or whose request is refused as too long, while nobody knows how it will end.
/// Then it is refused.
fn check_cut_turn(cut: usize, overflow: bool) {
    let (world, clock) = World::at_send_time();
    // The last step the cut takes is the long one.
    let ask = match cut {
        // As its words aren't JSON, the call holds none of them.
        1 => format!("/tool {LOOK} {HOLD} PRIVATE {}", bulk()),
        3 => format!(r#"/tool {LOOK} {{"note":"{HOLD} PRIVATE {}"}}"#, bulk()),
        _ => format!(r#"/tool {LOOK} {{"note":"{HOLD} PRIVATE"}}"#),
    };
    let so_far = if cut == 5 { bulk() } else { String::new() };
    // It reads the send, writes on, and waits for its provider to come back.
    let world = after_live_send_to(
        world,
        &ask,
        ScriptedModel::new(Box::new(move |_, step| match step {
            0 => Ok(vec![
                ModelEvent::TextDelta(format!("PRIVATE so far {so_far}")),
                ModelEvent::Block(ContentBlock::tool_use("look", LOOK, json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ]),
            _ => Err(ModelError::Unavailable("down".into())),
        })),
    );
    clock.advance(60_000);
    let store = world.daemon.arc_store().unwrap();
    let options = QueryOptions {
        max_rows: 1,
        max_bytes: 1_000,
    };
    let sql = "SELECT inbound_key AS k FROM turn_attempts WHERE status = 'pending'";
    let found = store.query_readonly(sql, options).unwrap();
    let key = found.rows[0]["k"].as_str().unwrap();

    let tokens = if overflow { 0 } else { 300_000 };
    let long = ScriptedModel::new(Box::new(move |_, _| Ok(reply(tokens))));
    turn(&world, "Anything new?", Trust::Family, &long);
    let quiet = ScriptedModel::new(Box::new(move |_, step| {
        if overflow && step == 0 {
            return Err(ModelError::ContextOverflow("too long".into()));
        }
        Ok(vec![
            ModelEvent::TextDelta(ouro_core::SILENT_REPLY.into()),
            // The chat is short again, so the turn after this one cuts nothing more.
            ModelEvent::Usage(Usage {
                input_tokens: 1_000,
                ..Usage::default()
            }),
            ModelEvent::Stop(StopReason::EndTurn),
        ])
    }));
    let trimmed = turn(&world, "And now?", Trust::Family, &quiet);
    // The saved chat keeps the undecided turn whole, so the send still waits for it.
    let waits = 1;
    assert_eq!(trimmed.trimmed_messages, cut);
    let request = quiet.requests().pop().unwrap();
    let shown: Vec<_> = (request.messages.iter()).map(|m| m.text()).collect();
    assert_eq!(shown.join("\n").matches(LINE).count(), 1, "{shown:?}");
    assert_eq!(waiting(&world), waits);
    let copies = || {
        let history = world.history(CHAT);
        let next = history
            .iter()
            .position(|(_, text)| text.contains("Anything new?"));
        let holds = |part: &[(String, String)]| part.iter().any(|(_, text)| text.contains(LINE));
        let (before, after) = history.split_at(next.unwrap());
        (holds(before), holds(after))
    };
    assert_eq!(copies(), (true, false));

    let (notes, now) = (
        CancelToken::new().steer_notes(),
        world.daemon.clock().now_ms(),
    );
    let refused = store.refuse_turn(key, "safety", None, &[], &notes, now);
    refused.unwrap();
    DaemonTurnRunner::new(world.daemon.clone(), world.model.clone(), LaneName::Outward)
        .refusal_settled(CHAT);
    assert_eq!(waiting(&world), 0);
    assert_eq!(copies(), (true, false));
    // A list of chats counts what the chat itself shows.
    let chats = world.daemon.conversation_summaries(100).unwrap().sessions;
    let chat = chats.iter().find(|chat| chat.id == CHAT).unwrap();
    assert_eq!(chat.message_count, world.history(CHAT).len());
    check_refused_send(&world);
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
        assert_eq!(said, ouro_sense_host::runner::REFUSAL_REPLY);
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
    // The cut takes these and the opening after them.
    if overflow {
        let earlier = ScriptedModel::new(Box::new(|_, _| Ok(reply(0))));
        for _ in 0..4 {
            turn(&world, "Earlier", Trust::Family, &earlier);
        }
    }
    // Output leaves before messages do, so the budget trim's call answers with too little to leave.
    let tool = if overflow {
        "sense_status"
    } else {
        "read_file"
    };
    // The cut ends with this message. As its words aren't JSON, the call holds none of them.
    let ask = format!("/tool {tool} {HOLD} {}", bulk());
    assert!(world.deliver_from(FAMILY_PHONE, "bridge", &ask));
    world.model.wait_until_held();
    assert!(send(&world.daemon));
    world.model.release();
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    clock.advance(60_000);

    // A person's lookalike survives the cut too. Only the genuine line belongs in the exchange.
    let quote = ScriptedModel::new(Box::new(move |_, _| {
        Ok(reply(if overflow { 0 } else { 240_000 }))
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

#[test]
fn a_turn_waiting_for_its_provider_goes_on_after_another_turn_trimmed_the_chat() {
    // All of it, then its opening and the message it sent, then its opening.
    for cut in [5, 3, 1] {
        check_trimmed_retry(FAMILY_PHONE, cut, false);
        check_trimmed_retry(GUEST_PHONE, cut, false);
    }
    check_trimmed_retry(FAMILY_PHONE, 5, true);
}

#[test]
fn a_turn_an_approval_paused_goes_on_after_other_turns_trimmed_the_chat() {
    check_paused_turn(false);
}

#[test]
fn a_turn_an_approval_paused_keeps_its_question_when_its_retry_is_too_long() {
    check_paused_turn(true);
}

/// `overflow` refuses the retry's first request as too long.
fn check_paused_turn(overflow: bool) {
    const ASK: &str = "Tell the harbour, then get us a table";
    const NEWS: &str = "The gate is shut.";
    let (world, clock) = World::at_send_time();
    let host = world.daemon.sense_host().unwrap();
    let step = |id: &str| {
        let block = if id == "tell" {
            let to = json!({"sense": "imessage", "conversation_id": "harbour", "text": NEWS});
            ContentBlock::tool_use(id, "send_message", to)
        } else {
            ContentBlock::tool_use(id, "book", json!({}))
        };
        Ok(vec![
            ModelEvent::Block(block),
            ModelEvent::Stop(StopReason::ToolUse),
        ])
    };
    *world.model.after_hold.lock().unwrap() =
        Some(ScriptedModel::new(Box::new(move |_, n| match n {
            0 => step("tell"),
            1 => step("book"),
            _ => Err(ModelError::Unavailable("down".into())),
        })));
    let trim = || {
        // Requests leave out this turn's message too: it is the long one.
        let long = ScriptedModel::new(Box::new(|_, _| Ok(reply(300_000))));
        let ask = format!("Anything new? {}", bulk());
        turn(&world, &ask, Trust::Family, &long);
        let later = ScriptedModel::new(Box::new(|_, _| Ok(reply(1_000))));
        let trimmed = turn(&world, "And now?", Trust::Family, &later);
        assert!(trimmed.trimmed_messages > 0);
        let request = later.requests().pop().unwrap();
        assert!(!request.messages.iter().any(|m| m.text().contains(ASK)));
        // The saved chat still holds the message that first told of the skill.
        let told = |m: &ouro_core::Message| {
            ouro_mind::prompt::turn_context_of(m)
                .is_some_and(|said| said.contains("\n- expenses: Files receipts."))
        };
        assert!(told(request.messages.last().unwrap()));
        assert_eq!(request.messages.iter().filter(|m| told(m)).count(), 1);
    };
    assert!(world.deliver_from(FAMILY_PHONE, "bridge", ASK));
    assert!(host.wait_idle(WAIT));
    // The approval, whose own first try then loses the provider.
    assert!(world.deliver_from(FAMILY_PHONE, "bridge", "1"));
    assert!(host.wait_idle(WAIT));
    let skill = world.root.join("skills/expenses");
    std::fs::create_dir_all(&skill).unwrap();
    let text = "---\nname: expenses\ndescription: Files receipts.\n---\nAttach each one.\n";
    std::fs::write(skill.join("SKILL.md"), text).unwrap();
    trim();
    // The chat is over its limit when the answer is tried again, too.
    let long = ScriptedModel::new(Box::new(|_, _| Ok(reply(400_000))));
    turn(&world, "And later?", Trust::Family, &long);

    let calls = |request: &ModelRequest, id: &str| {
        let calls = request.messages.iter().flat_map(|m| m.tool_uses());
        calls.filter(|call| call.0 == id).count()
    };
    *world.model.after_hold.lock().unwrap() =
        Some(ScriptedModel::new(Box::new(move |request, n| {
            if overflow && n == 0 {
                return Err(ModelError::ContextOverflow("too long".into()));
            }
            if !overflow && calls(request, "tell") == 0 {
                return step("tell");
            }
            Ok(vec![
                ModelEvent::TextDelta("All done.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ])
        })));
    let before = world.model.requests.lock().unwrap().len();
    clock.advance(3_600_000);
    host.poll_outage_replays();
    assert!(host.wait_idle(WAIT));
    let sent = world.outbox.sent();
    assert_eq!(sent.last().unwrap().1, "All done.");
    assert_eq!(sent.iter().filter(|(_, text)| text == NEWS).count(), 1);
    let requests = world.model.requests.lock().unwrap();
    assert_eq!(requests.len(), before + 1 + usize::from(overflow));
    let retried = requests.last().unwrap();
    assert!(retried.messages[0].text().contains(ASK));
    // Too long, it leaves out the step before the approved one, and says so.
    let told = usize::from(!overflow);
    assert_eq!((calls(retried, "tell"), calls(retried, "book")), (told, 1));
    let left_out = "This turn's oldest steps are too long to show here.";
    let last = &retried.messages.last().unwrap().content;
    assert_eq!(json!(last).to_string().contains(left_out), overflow);
    let booked = |block: &ContentBlock| {
        matches!(block, ContentBlock::ToolResult { tool_use_id, content, .. }
            if tool_use_id == "book" && content == "booked")
    };
    let mut blocks = retried.messages.iter().flat_map(|m| &m.content);
    assert!(blocks.any(booked));
}

fn look_step(tokens: u64) -> Vec<ModelEvent> {
    vec![
        ModelEvent::Block(ContentBlock::tool_use("look", LOOK, json!({}))),
        ModelEvent::Usage(Usage {
            input_tokens: tokens,
            ..Usage::default()
        }),
        ModelEvent::Stop(StopReason::ToolUse),
    ]
}

/// Only what a turn's own request held makes it large, or a cut it saved before it failed.
#[test]
fn a_cut_is_made_once_whatever_becomes_of_the_turns_around_it() {
    let (world, clock) = World::at_send_time();
    let host = world.daemon.sense_host().unwrap();
    *world.model.after_hold.lock().unwrap() =
        Some(ScriptedModel::new(Box::new(|_, step| match step {
            0 => Ok(look_step(0)),
            _ => Err(ModelError::Unavailable("down".into())),
        })));
    assert!(world.deliver_from(FAMILY_PHONE, "bridge", "Is the gate shut?"));
    assert!(host.wait_idle(WAIT));
    // About 200,000 tokens.
    let long = format!("Read this: {}", "harbour ".repeat(100_000));
    let model = ScriptedModel::new(Box::new(|_, _| Ok(reply(400_000))));
    turn(&world, &long, Trust::Family, &model);

    // This one trims the chat, takes a step and fails.
    let mut request = TurnRequest::new(CHAT, "What was that?");
    request.inbound_key = Some(world.next_key("turn"));
    request.trust = Trust::Family;
    let failing = ScriptedModel::new(Box::new(|_, step| match step {
        0 => Ok(look_step(1_000)),
        _ => Err(ModelError::Unavailable("down".into())),
    }));
    world.daemon.run_turn(&request, &failing).unwrap_err();
    let untrimmed = |text: &str| {
        let model = ScriptedModel::new(Box::new(|_, _| Ok(reply(1_000))));
        assert_eq!(
            turn(&world, text, Trust::Family, &model).trimmed_messages,
            0,
            "{text}"
        );
        let request = model.requests().pop().unwrap();
        let texts: Vec<_> = request.messages.iter().map(|m| m.text()).collect();
        assert!(!texts.iter().any(|t| t.contains("Read this: harbour")));
        texts
    };
    untrimmed("And now?");

    // The waiting turn has all of the chat back for its own request, which is a large one.
    *world.model.after_hold.lock().unwrap() =
        Some(ScriptedModel::new(Box::new(|_, _| Ok(reply(250_000)))));
    let before = world.model.requests.lock().unwrap().len();
    clock.advance(3_600_000);
    host.poll_outage_replays();
    assert!(host.wait_idle(WAIT));
    let retried = world.model.requests.lock().unwrap()[before..].to_vec();
    assert_eq!(retried.len(), 1);
    let holds = |m: &ouro_core::Message| m.text().contains("Read this: harbour");
    assert!(retried[0].messages.iter().any(holds));
    let texts = untrimmed("Thanks");
    assert!(!texts.last().unwrap().contains("Older messages left"));
    assert!(texts.iter().any(|t| t.contains("And now?")));
}

/// What a refused turn read is hidden from later turns, so it doesn't count.
#[test]
fn a_refused_turn_leaves_the_chat_as_small_as_it_was() {
    let (world, _) = World::at_send_time();
    // Four of these are over the limit. The refused turn cuts the chat, and then its own message is
    // the long one.
    for (before, own) in [(4, 0), (0, 4)] {
        let ask = format!("Read this: {}", bulk().repeat(own));
        let model = ScriptedModel::new(Box::new(|request, _| Ok(measured_reply(request))));
        let earlier = format!("Anything new? {}", bulk().repeat(before));
        turn(&world, &earlier, Trust::Family, &model);
        let mut request = TurnRequest::new(CHAT, &ask);
        request.inbound_key = Some(world.next_key("turn"));
        request.trust = Trust::Family;
        let refusing = ScriptedModel::new(Box::new(|request, step| match step {
            0 => {
                let mut step = measured_reply(request);
                step[0] = ModelEvent::Block(ContentBlock::tool_use("look", LOOK, json!({})));
                step[2] = ModelEvent::Stop(StopReason::ToolUse);
                Ok(step)
            }
            _ => Err(ModelError::Refused("safety".into())),
        }));
        let refused = world.daemon.run_turn(&request, &refusing).unwrap();
        assert_eq!(refused.status, "refused");
        let next = turn(&world, "And now?", Trust::Family, &model);
        assert_eq!(next.trimmed_messages, 0, "{before} {own}");
    }
}

#[test]
fn a_turn_refused_after_its_approval_leaves_the_chat_as_small_as_it_was() {
    let (world, _) = World::at_send_time();
    let model = ScriptedModel::new(Box::new(|request, _| Ok(measured_reply(request))));
    turn(&world, "Anything new?", Trust::Family, &model);
    // Over the limit by itself.
    let ask = format!("Get us a table {}", bulk().repeat(4));
    let mut request = TurnRequest::new(CHAT, &ask);
    request.inbound_key = Some(world.next_key("table"));
    request.trust = Trust::Family;
    let asking = ScriptedModel::new(Box::new(|request, _| {
        let mut step = measured_reply(request);
        step[0] = ModelEvent::Block(ContentBlock::tool_use("book", "book", json!({})));
        step[2] = ModelEvent::Stop(StopReason::ToolUse);
        Ok(step)
    }));
    let card = world.daemon.run_turn(&request, &asking).unwrap();
    let card = card.approval.unwrap();
    let answer = ApprovalAnswer {
        checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
        digest: card["digest"].as_str().unwrap().into(),
        approved: true,
        actor_trust: Trust::Family,
    };
    let refusing = ScriptedModel::new(Box::new(|_, _| Err(ModelError::Refused("safety".into()))));
    let refused = world
        .daemon
        .decide_approval(&answer, None, LaneName::Outward, &refusing)
        .unwrap();
    assert_eq!(refused.status, "refused");
    let next = turn(&world, "And now?", Trust::Family, &model);
    assert_eq!(next.trimmed_messages, 0);
}

#[test]
fn a_turn_too_long_for_the_model_keeps_its_question_and_steps_in_the_chat() {
    let (world, _) = World::at_send_time();
    let mut request = TurnRequest::new(CHAT, "Which gate is it?");
    request.inbound_key = Some(world.next_key("gate"));
    request.trust = Trust::Family;
    let interrupted = ScriptedModel::new(Box::new(|_, step| match step {
        0 => Ok(vec![
            ModelEvent::TextDelta("The first half".into()),
            ModelEvent::Stop(StopReason::MaxTokens),
        ]),
        1 => Ok(look_step(1_000)),
        _ => Err(ModelError::InvalidRequest("interrupted".into())),
    }));
    world.daemon.run_turn(&request, &interrupted).unwrap_err();
    let long = ScriptedModel::new(Box::new(|_, step| match step {
        0 => Err(ModelError::ContextOverflow("too long".into())),
        _ => Ok(reply(1_000)),
    }));
    world.daemon.run_turn(&request, &long).unwrap();
    let half = |m: &ouro_core::Message| m.text().contains("The first half");
    assert!(!long.requests()[1].messages.iter().any(half));

    let next = ScriptedModel::new(Box::new(|_, _| Ok(reply(1_000))));
    turn(&world, "Thanks", Trust::Family, &next);
    assert!(next.requests()[0].messages.iter().any(half));
    let history = world.history(CHAT);
    for text in ["Which gate is it?", "The first half"] {
        assert!(
            history.iter().any(|(_, said)| said.contains(text)),
            "{text}"
        );
    }
}

/// A turn takes two steps and loses its provider. Then the chat has grown too long, or a request
/// there is refused as too long, so a later turn is sent it without its first `cut` messages. The
/// first turn's retry still knows its message and what it did.
fn check_trimmed_retry(phone: &str, cut: usize, overflow: bool) {
    const ASK: &str = "Tell the harbour that the gate is shut";
    const NEWS: &str = "The gate is shut.";
    let (world, clock) = World::at_send_time();
    let host = world.daemon.sense_host().unwrap();
    // A guest's turn can't write to other chats, so it only looks.
    let tell = move || {
        if phone == FAMILY_PHONE {
            let to = json!({"sense": "imessage", "conversation_id": "harbour", "text": NEWS});
            ContentBlock::tool_use("tell", "send_message", to)
        } else {
            ContentBlock::tool_use("tell", LOOK, json!({}))
        }
    };
    let first = tell();
    let step = |block: ContentBlock| {
        Ok(vec![
            ModelEvent::Block(block),
            ModelEvent::Stop(StopReason::ToolUse),
        ])
    };
    // The last step the cut takes is the long one.
    let long_step = move |block: ContentBlock, long: bool| {
        let mut events = step(block)?;
        if long {
            events.insert(0, ModelEvent::TextDelta(bulk()));
        }
        Ok(events)
    };
    let ask = if cut == 1 {
        format!("{ASK} {}", bulk())
    } else {
        ASK.into()
    };
    *world.model.after_hold.lock().unwrap() =
        Some(ScriptedModel::new(Box::new(move |_, n| match n {
            0 => long_step(first.clone(), cut == 3),
            1 => long_step(ContentBlock::tool_use("look", LOOK, json!({})), cut == 5),
            _ => Err(ModelError::Unavailable("down".into())),
        })));
    let staging = world.dir.path().join("companion.ouro/state/senses/staging");
    std::fs::create_dir_all(&staging).unwrap();
    let path = staging.join("gate.png");
    let png = b"\x89PNG\r\n\x1a\npixels";
    std::fs::write(&path, png).unwrap();
    let picture = AttachmentRef {
        handle: "attachment:imessage:gate".into(),
        mime: "image/png".into(),
        bytes: png.len() as u64,
        name: Some("gate.png".into()),
        path: Some(path.to_string_lossy().into()),
    };
    assert!(world.deliver_with(phone, "bridge", &ask, vec![picture]));
    assert!(host.wait_idle(WAIT));
    let told = || {
        let sent = world.outbox.sent();
        sent.iter().filter(|(_, text)| text == NEWS).count()
    };
    let sends = usize::from(phone == FAMILY_PHONE);
    assert_eq!(told(), sends);

    let tokens = if overflow { 0 } else { 300_000 };
    let long = ScriptedModel::new(Box::new(move |_, _| Ok(reply(tokens))));
    turn(&world, "Anything new?", Trust::Family, &long);
    let later = ScriptedModel::new(Box::new(move |request, _| {
        // The picture goes first, and the request is still too long without it.
        if overflow && request.messages.iter().any(|m| m.text().contains(ASK)) {
            return Err(ModelError::ContextOverflow("too long".into()));
        }
        Ok(reply(1_000))
    }));
    let trimmed = turn(&world, "And now?", Trust::Family, &later);
    assert_eq!(trimmed.trimmed_messages, cut);
    let request = later.requests().pop().unwrap();
    let shown = |request: &ModelRequest, id: &str| {
        let calls = request.messages.iter().flat_map(|m| m.tool_uses());
        calls.filter(|call| call.0 == id).count()
    };
    assert!(!request.messages.iter().any(|m| m.text().contains(ASK)));
    assert_eq!(shown(&request, "tell"), usize::from(cut < 3));
    assert_eq!(shown(&request, "look"), usize::from(cut < 5));

    // The cut stays where it is while the turn waits.
    let still = ScriptedModel::new(Box::new(|_, _| Ok(reply(1_000))));
    let next = turn(&world, "And now?", Trust::Family, &still);
    assert_eq!(next.trimmed_messages, 0);
    let next = still.requests().pop().unwrap();
    assert_eq!(next.messages[0].text(), request.messages[0].text());
    assert!(
        !next
            .messages
            .last()
            .unwrap()
            .text()
            .contains("Older messages left")
    );

    // The provider is back. A turn that doesn't see what it did does it again.
    let again = tell();
    *world.model.after_hold.lock().unwrap() =
        Some(ScriptedModel::new(Box::new(move |request, _| {
            let calls = request.messages.iter().flat_map(|m| m.tool_uses());
            if calls.filter(|call| call.0 == "tell").count() == 0 {
                return step(again.clone());
            }
            Ok(vec![
                ModelEvent::TextDelta("All done.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ])
        })));
    let before = world.model.requests.lock().unwrap().len();
    clock.advance(3_600_000);
    host.poll_outage_replays();
    assert!(host.wait_idle(WAIT));
    assert_eq!(world.outbox.sent().last().unwrap().1, "All done.");
    assert_eq!(told(), sends);
    let requests = world.model.requests.lock().unwrap();
    assert_eq!(requests.len(), before + 1);
    let retried = &requests[before];
    assert!(retried.messages[0].text().contains(ASK));
    let pictures = retried.messages[0].content.iter().filter(|block| {
        matches!(block, ContentBlock::Media { handle, .. } if handle.starts_with("data:image/png;base64,"))
    });
    assert_eq!(pictures.count(), 1);
    assert_eq!((shown(retried, "tell"), shown(retried, "look")), (1, 1));
    drop(requests);

    // It is over, so the next turn takes what was left out from the saved chat. The question is
    // left where the retry repeated it.
    let last = ScriptedModel::new(Box::new(|_, _| Ok(reply(1_000))));
    let next = turn(&world, "Thanks", Trust::Family, &last);
    assert_eq!(next.trimmed_messages, 0);
    let history = world.history(CHAT);
    let mut asked = history.iter().filter(|(_, text)| text.contains(ASK));
    assert!(asked.all(|(_, text)| text.contains("The message you were answering:")));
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
            .filter(|(_, text)| text == ouro_sense_host::runner::REFUSAL_REPLY);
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
