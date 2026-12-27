use super::{FAMILY_PHONE, HOLD, WAIT, World, sent_by};
use ouro_core::message::sendable_messages;
use ouro_core::policy::ApprovalAnswer;
use ouro_core::{ContentBlock, ModelError, ModelEvent, ModelRequest, StopReason, Trust, Usage};
use ouro_daemon::recent_exchange::recent_exchange;
use ouro_daemon::{Daemon, TurnReport, TurnRequest};
use ouro_mind::LaneName;
use ouro_mind::testing::ScriptedModel;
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
    let (world, clock) = World::at_send_time();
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
    let card = turn(&world, "PRIVATE booking", Trust::Family, &model)
        .approval
        .unwrap();
    let answer = ApprovalAnswer {
        checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
        digest: card["digest"].as_str().unwrap().into(),
        approved: true,
        actor_trust: Trust::Family,
    };
    clock.advance(60_000);
    let refusing = ScriptedModel::failing(ModelError::Refused("safety".into()));
    let report = world
        .daemon
        .decide_approval(&answer, None, LaneName::Outward, &refusing)
        .unwrap();
    assert_eq!(report.status, "refused");
    assert!(
        refusing.requests()[0]
            .messages
            .last()
            .unwrap()
            .text()
            .contains(&sent_by("cli:w", LINE))
    );

    let next = ScriptedModel::new(Box::new(|_, _| Ok(reply(0))));
    turn(&world, "Did you send it?", Trust::Friend, &next);
    check_send(&world, &next.requests()[0]);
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
