//! One being, many sessions: replays of two real failures where one of an agent's sessions
//! did not know what another had just done.
//!
//! Double reply: the owner's 1:1 session sent Sam an apology in the Book club group
//! with `send_message`. Later a one-shot scheduled check, which looked only for turns *in*
//! the group, found none and sent nearly the same apology again. Every turn now carries the
//! "now" board, so the scheduled turn sees the 1:1's send before it decides.
//!
//! Hold the reply: while the group's turn was drafting, the owner asked in their 1:1 to hold it, and the
//! 1:1's turn had no way to reach the group's. Now it sees the group in flight on its board and
//! taps it with `steer_session`; the group's turn sees the hold before its next step.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_arc::{InboundEvent, SideEffectAttempt};
use ouro_core::{
    CancelToken, Clock, ContentBlock, ManualClock, Message, ModelError, ModelExecutor,
    ModelRequest, ModelStream, Trust,
};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};
use ouro_mind::prompt::{TURN_CONTEXT_CLOSE, turn_context_of};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 2026-12-20T14:30:00Z.
const T1430: u64 = 1_797_777_000_000;
const MIN: u64 = 60_000;
const OWNER: &str = "+15550100100";
const SAM: &str = "+15550100200";
const GROUP: &str = "chat-consciousness-tbd";
const OWNER_CHAT: &str = "chat-owner";
const APOLOGY: &str = "sam!! sorry for the radio silence, had a gremlin in my wiring";

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("agent.ouro");
    write(
        &root,
        "agent.json",
        &json!({
            "name": "agent",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
        })
        .to_string(),
    );
    write(&root, "psyche/SOUL.md", "Answer people.");
    for (id, name, trust, ext) in [
        ("friend-owner", "Pat", "family", OWNER),
        ("friend-sam", "Sam", "friend", SAM),
    ] {
        write(
            &root,
            &format!("friends/{id}.json"),
            &json!({
                "id": id, "name": name, "kind": "human", "trustLevel": trust,
                "externalIds": [{"provider": "imessage", "externalId": ext}],
            })
            .to_string(),
        );
    }
    root
}

/// An iMessage arriving, journaled as the sense host journals it.
fn inbound(d: &Daemon, id: &str, conv: &str, from: &str, chat_name: Option<&str>, text: &str) {
    let mut meta = json!({"is_group": chat_name.is_some()});
    if let Some(name) = chat_name {
        meta["chat_name"] = json!(name);
    }
    let payload = json!({
        "sense_id": "imessage",
        "params": {
            "conversation_id": conv, "transport": "imessage", "sender_external_id": from,
            "content_blocks": [{"kind": "text", "text": text}], "transport_meta": meta,
        },
    });
    let key = format!("imessage:imessage:bb:msg:{id}");
    let arc = d.arc_store().unwrap();
    arc.record_inbound(
        &InboundEvent {
            transport: "imessage",
            idempotency_key: &key,
            payload: &payload,
        },
        d.clock().now_ms(),
    )
    .unwrap();
}

/// A delivered message, journaled as `send_message` journals it from `session`.
fn delivered(d: &Daemon, key: &str, conv: &str, text: &str) {
    let arc = d.arc_store().unwrap();
    let now = d.clock().now_ms();
    arc.begin_side_effect_with_payload(
        &SideEffectAttempt {
            idempotency_key: key,
            action: "sense.outbound",
            digest: "d",
            supports_idempotency: true,
            can_reconcile: false,
        },
        &json!({"transport": "imessage", "conversation_id": conv, "text": text, "kind": "message"}),
        None,
        now,
    )
    .unwrap();
    arc.record_receipt(key, &json!({"delivered_at": now}), now)
        .unwrap();
}

struct Recording(Mutex<Vec<ModelRequest>>);

impl ModelExecutor for Recording {
    fn complete(
        &self,
        req: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        self.0.lock().unwrap().push(req.clone());
        SyntheticModel.complete(req, cancel)
    }
}

fn turn_context(req: &ModelRequest) -> String {
    let block = req.messages.iter().rev().find_map(turn_context_of).unwrap();
    block.strip_suffix(TURN_CONTEXT_CLOSE).unwrap().to_string()
}

#[test]
fn rest_ends_the_turn_and_other_sessions_can_see_why() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let clock = Arc::new(ManualClock::new(T1430));
    let d = Daemon::open(&root).unwrap().with_clock(clock.clone());
    inbound(&d, "E1", GROUP, SAM, Some("Book club"), "thanks");
    let session = format!("imessage:{GROUP}");
    let mut req = TurnRequest::new(&session, r#"/tool rest {"reason":"already answered"}"#);
    req.transport = Some("imessage".into());
    let model = Recording(Mutex::new(Vec::new()));
    let report = d.run_turn(&req, &model).unwrap();
    assert_eq!(model.0.lock().unwrap().len(), 1, "no second model call");
    assert_eq!(report.to_json()["rest"]["reason"], "already answered");
    assert_eq!(report.status, "completed");
    assert!(ouro_core::is_silent_reply(&report.text) && report.delivered.is_empty());
    let arc = d.arc_store().unwrap();
    let saved = arc.session_history_blob(&session).unwrap().unwrap();
    let history: Vec<Message> = serde_json::from_str(&saved).unwrap();
    let [(id, tool, args)] = history[1].tool_uses()[..] else {
        panic!("{history:?}")
    };
    assert_eq!(
        (tool, args),
        ("rest", &json!({"reason":"already answered"}))
    );
    assert!(
        matches!(&history[2].content[..], [ContentBlock::ToolResult {tool_use_id, content, is_error: false, ..}] if tool_use_id == id && content.contains("already answered"))
    );
    assert_eq!(history.len(), 3);
    let journal = arc
        .get_side_effect(&format!("rest:{}", report.inbound_key))
        .unwrap()
        .unwrap();
    assert_eq!(journal.receipt.unwrap()["reason"], "already answered");

    clock.advance(2 * MIN);
    let mut peek = TurnRequest::new(
        "imessage:chat-owner",
        &format!("/tool peek_session {}", json!({"session": session})),
    );
    peek.trust = Trust::Family;
    let model = Recording(Mutex::new(Vec::new()));
    d.run_turn(&peek, &model).unwrap();
    let seen = model.0.lock().unwrap();
    let board = turn_context(&seen[0]);
    assert!(
        board.contains("rested in imessage group \"Book club\" 2m ago: already answered"),
        "{board}"
    );
    let ContentBlock::ToolResult { content, .. } = &seen[1].messages.last().unwrap().content[0]
    else {
        panic!()
    };
    let result: serde_json::Value = serde_json::from_str(content).unwrap();
    assert_eq!(result["last_rest"]["reason"], "already answered");
    assert_eq!(result["sent_newest_first"], json!([]));
}

#[test]
fn retried_inbound_reuses_the_decision_but_separate_unkeyed_turns_do_not() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let d = Daemon::open(&root).unwrap();
    let model = Recording(Mutex::new(Vec::new()));
    let mut req = TurnRequest::new("acp:one", r#"/tool rest {"reason":"listening"}"#);
    let run = |r: &TurnRequest| {
        d.run_turn_unjournaled(r, &model, CancelToken::new())
            .unwrap()
    };
    let first = run(&req);
    req.message = r#"/tool rest {"reason":"already answered"}"#.into();
    let next = run(&req);
    assert_ne!(first.inbound_key, next.inbound_key);
    assert!(ouro_core::is_silent_reply(&next.text));
    req.inbound_key = Some(next.inbound_key.clone());
    let again = run(&req);
    assert!(ouro_core::is_silent_reply(&again.text));
    let store = d.arc_store().unwrap();
    store.record_rest("interrupted", &json!({"session":"acp:two","call_id":"last","reason":"listening","result":"rested: listening"}), T1430).unwrap();
    let mut recovery = TurnRequest::new("acp:two", "Thanks!");
    recovery.inbound_key = Some("interrupted".into());
    assert!(ouro_core::is_silent_reply(&run(&recovery).text));
    let history: Vec<Message> =
        serde_json::from_str(&store.session_history_blob("acp:two").unwrap().unwrap()).unwrap();
    assert_eq!(history[1].tool_uses()[0].0, "last");
    assert!(
        matches!(&history[2].content[0], ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "last")
    );
    assert_eq!(model.0.lock().unwrap().len(), 2);
}

#[test]
fn a_silent_final_step_never_streams_the_marker_after_progress() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let d = Daemon::open(&root).unwrap();
    let model = ouro_mind::testing::ScriptedModel::new(Box::new(|req, _| {
        use ouro_core::{ModelEvent::*, StopReason};
        if req.messages.len() == 1 {
            Ok(vec![
                TextDelta("Checking.".into()),
                Block(ContentBlock::tool_use("status", "sense_status", json!({}))),
                Stop(StopReason::ToolUse),
            ])
        } else {
            Ok(vec![
                TextDelta("NO_".into()),
                TextDelta("REPLY".into()),
                Stop(StopReason::EndTurn),
            ])
        }
    }));
    let mut visible = String::new();
    let report = d
        .run_turn_streaming(
            &TurnRequest::new("telegram:one", "check"),
            &model,
            &mut |text| visible.push_str(text),
        )
        .unwrap();
    assert!(ouro_core::is_silent_reply(&report.text));
    assert_eq!(visible, "Checking.");
}

#[test]
fn malformed_or_blocked_rest_does_not_end_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let d = Daemon::open(&root).unwrap();
    for (session, input) in [
        ("empty", json!({"reason":"   "})),
        ("other", json!({"reason":"ok", "conversation_id":"another"})),
    ] {
        let req = TurnRequest::new(session, &format!("/tool rest {input}"));
        let report = d.run_turn(&req, &SyntheticModel).unwrap();
        assert_eq!(report.steps, 2);
        assert!(!ouro_core::is_silent_reply(&report.text));
        assert!(
            d.arc_store()
                .unwrap()
                .get_side_effect(&format!("rest:{}", report.inbound_key))
                .unwrap()
                .is_none()
        );
    }
    write(&root, "hooks.json", &json!({"hooks":[{"event":"preToolUse","matcher":"rest","action":{"decision":"block","reason":"blocked for test"}}]}).to_string());
    let report = d
        .run_turn(
            &TurnRequest::new("blocked", r#"/tool rest {"reason":"listening"}"#),
            &SyntheticModel,
        )
        .unwrap();
    assert!(report.text.contains("blocked for test"), "{}", report.text);
}

#[test]
fn a_group_rest_names_the_question_still_owed_even_when_someone_else_speaks() {
    use ouro_sense_host::identity::{GroupChat, Participant};
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let clock = Arc::new(ManualClock::new(T1430));
    let d = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let model = ouro_mind::testing::ScriptedModel::new(Box::new(|_, _| {
        Ok(vec![
            ouro_core::ModelEvent::Block(ContentBlock::tool_use(
                "listen",
                "rest",
                json!({"reason":"listening"}),
            )),
            ouro_core::ModelEvent::Stop(ouro_core::StopReason::ToolUse),
        ])
    }));
    let mut req = TurnRequest::new("imessage:club", "Agent, can you bring the book?");
    req.transport = Some("imessage".into());
    req.sender_name = Some("Sam".into());
    req.group = Some(GroupChat {
        name: Some("Book club".into()),
        participants: vec![Participant {
            handle: OWNER.into(),
            friend: Some(("Pat".into(), "pat".into())),
        }],
    });
    d.run_turn(&req, &model).unwrap();
    clock.advance(4 * MIN);
    req.message = "Pat, did you read it?".into();
    d.run_turn(&req, &model).unwrap();
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    let own = turn_context(&requests[0]);
    assert!(
        own.contains("Sam asked you") && own.contains("owed"),
        "{own}"
    );
    let next = turn_context(&requests[1]);
    assert!(
        next.contains("Sam asked Pat") && next.contains("not you"),
        "{next}"
    );
    assert!(
        next.contains("you said 0 of last 2") && next.contains("1 owed by you"),
        "{next}"
    );
    assert!(next.contains("bring the book"), "{next}");
    let ContentBlock::ToolResult { content, .. } = &requests[1].messages[2].content[0] else {
        panic!()
    };
    assert!(
        content.contains("still owed") && content.contains("bring the book"),
        "{content}"
    );
}

#[cfg(unix)]
#[test]
fn rest_hook_receives_the_bound_chat_and_the_decision_even_without_a_tapback_transport() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let log = root.join("seen.json");
    write(
        &root,
        "hooks.json",
        &json!({"hooks":[{"event":"postToolUse","matcher":"rest",
        "action":{"command":"/bin/sh","args":["-c","cat > \"$1\"","hook",log]}}]})
        .to_string(),
    );
    let d = Daemon::open(&root).unwrap();
    let mut req = TurnRequest::new(
        "imessage:club",
        r#"/tool rest {"reason":"listening","react":"heart"}"#,
    );
    req.transport = Some("imessage".into());
    req.reply_to = Some(ouro_sense_host::runner::ReplyTo {
        sense: "imessage".into(),
        conversation_id: "club".into(),
        message_id: Some("one".into()),
    });
    let report = d.run_turn(&req, &SyntheticModel).unwrap();
    assert!(ouro_core::is_silent_reply(&report.text));
    assert!(
        report.to_json()["rest"]["react"].is_null(),
        "no tapback was delivered"
    );
    let hook: serde_json::Value = serde_json::from_slice(&std::fs::read(log).unwrap()).unwrap();
    assert_eq!(hook["session_id"], "imessage:club");
    assert_eq!(hook["chat"]["conversation_id"], "club");
    assert_eq!(hook["chat"]["sense"], "imessage");
    assert_eq!(
        hook["tool_input"],
        json!({"reason":"listening", "react":"heart"})
    );
    assert!(
        hook["tool_response"]["content"]
            .as_str()
            .unwrap()
            .contains("not sent")
    );
}

#[test]
fn a_scheduled_check_sees_the_apology_another_session_already_sent() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let clock = Arc::new(ManualClock::new(T1430));
    let d = Daemon::open(&root)
        .unwrap()
        .with_clock(Arc::clone(&clock) as Arc<dyn Clock>);

    inbound(
        &d,
        "E1",
        GROUP,
        SAM,
        Some("Book club"),
        "just saw the movie!!",
    );
    inbound(
        &d,
        "A1",
        OWNER_CHAT,
        OWNER,
        None,
        "can you answer sam in the group?",
    );
    // the owner's 1:1 session answers Sam in the group with `send_message`.
    delivered(
        &d,
        &format!("tool:send_message:imessage:{OWNER_CHAT}:toolu_01Eb:1938d5c7542c7a43"),
        GROUP,
        APOLOGY,
    );

    clock.advance(48 * MIN);
    let model = Recording(Mutex::new(Vec::new()));
    let mut req = TurnRequest::new(
        "scheduled:task-check-sam",
        "[Scheduled Task: check Sam got answered]\nIf Sam still hasn't had a reply, reply now.",
    );
    req.transport = Some("scheduler".into());
    d.run_turn(&req, &model).unwrap();

    let seen = turn_context(&model.0.lock().unwrap()[0]);
    assert!(seen.contains("now (your other sessions"), "{seen}");
    assert!(
        seen.contains(&format!(
            "- sent 48m ago to imessage group \"Book club\" by imessage chat with Pat via send_message: \"{APOLOGY}\""
        )),
        "{seen}"
    );
}

#[test]
fn a_chat_turn_leaves_its_own_chat_off_the_board_and_promises_show_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let clock = Arc::new(ManualClock::new(T1430));
    let d = Daemon::open(&root)
        .unwrap()
        .with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
    inbound(&d, "E1", GROUP, SAM, Some("Book club"), "hi");
    delivered(&d, "out:imessage:imessage:bb:msg:E1:1", GROUP, "hey sam");
    let arc = d.arc_store().unwrap();
    for (id, friend, due) in [
        ("p-ari", "friend-owner", "2026-12-21T00:00:00Z"),
        ("p-sam", "friend-sam", "2026-12-19T00:00:00Z"),
        ("p-later", "friend-sam", "2027-02-01T00:00:00Z"),
    ] {
        arc.put_record(
            ouro_arc::KIND_OBLIGATIONS,
            id,
            &json!({"content": format!("promise {id}"), "status": "pending", "dueAt": due,
                    "origin": {"friendId": friend}}),
        )
        .unwrap();
    }

    let model = Recording(Mutex::new(Vec::new()));
    let mut req = TurnRequest::new(&format!("imessage:{GROUP}"), "hi again");
    req.transport = Some("imessage".into());
    req.friend_id = Some("friend-sam".into());
    d.run_turn(&req, &model).unwrap();
    let seen = turn_context(&model.0.lock().unwrap()[0]);
    // Its own chat's send is in its history, Sam's own promises are in her continuity, and
    // promises not due soon wait.
    assert!(!seen.contains("hey sam"), "{seen}");
    assert!(
        !seen.contains("[p-sam]") && !seen.contains("p-later"),
        "{seen}"
    );
    assert!(
        seen.contains("- promise due 2026-12-21: promise p-ari [p-ari]"),
        "{seen}"
    );

    // In the owner's chat, the group's last send is on the board, from the group's own turn.
    let mut req = TurnRequest::new(&format!("imessage:{OWNER_CHAT}"), "what's up");
    req.transport = Some("imessage".into());
    d.run_turn(&req, &model).unwrap();
    let seen = turn_context(model.0.lock().unwrap().last().unwrap());
    assert!(
        seen.contains("to imessage group \"Book club\" by that chat's own turn: \"hey sam\""),
        "{seen}"
    );
    assert!(
        seen.contains("overdue since 2026-12-19: promise p-sam"),
        "{seen}"
    );
}

/// The group's model: says when the turn has started, then drafts (calls a tool) only once
/// released, so the turn is mid-draft while the 1:1 runs.
struct Drafting {
    started: Mutex<Option<mpsc::Sender<()>>>,
    release: Mutex<mpsc::Receiver<()>>,
    seen: Mutex<Vec<ModelRequest>>,
}

impl ModelExecutor for Drafting {
    fn complete(
        &self,
        req: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        self.seen.lock().unwrap().push(req.clone());
        if let Some(started) = self.started.lock().unwrap().take() {
            started.send(()).unwrap();
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
        }
        SyntheticModel.complete(req, cancel)
    }
}

#[test]
fn the_owner_holds_a_groups_reply_from_their_own_chat() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let clock = Arc::new(ManualClock::new(T1430));
    let d = Daemon::open(&root)
        .unwrap()
        .with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
    inbound(
        &d,
        "E1",
        GROUP,
        SAM,
        Some("Book club"),
        "what did everyone think?",
    );
    let group = format!("imessage:{GROUP}");

    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let drafting = Drafting {
        started: Mutex::new(Some(started_tx)),
        release: Mutex::new(release_rx),
        seen: Mutex::new(Vec::new()),
    };
    let one_to_one = Recording(Mutex::new(Vec::new()));
    std::thread::scope(|s| {
        let group_turn = s.spawn(|| {
            let mut req = TurnRequest::new(&group, "/tool sense_status {}");
            req.transport = Some("imessage".into());
            d.run_turn(&req, &drafting).unwrap()
        });
        started_rx.recv_timeout(Duration::from_secs(30)).unwrap();

        let tap = json!({"session": group, "guidance": "hold your reply, the owner wants to add something"});
        let mut req = TurnRequest::new(
            &format!("imessage:{OWNER_CHAT}"),
            &format!("/tool steer_session {tap}"),
        );
        req.transport = Some("imessage".into());
        req.trust = Trust::Family;
        let report = d.run_turn(&req, &one_to_one).unwrap();
        assert_eq!(report.status, "completed");

        release_tx.send(()).unwrap();
        group_turn.join().unwrap();
    });

    let board = turn_context(&one_to_one.0.lock().unwrap()[0]);
    assert!(
        board.contains(&format!("(session {group})")) && board.contains("in flight"),
        "{board}"
    );
    let results = serde_json::to_string(&one_to_one.0.lock().unwrap()[1].messages).unwrap();
    assert!(results.contains("steered"), "{results}");
    let next_step = serde_json::to_string(&drafting.seen.lock().unwrap()[1].messages).unwrap();
    assert!(
        next_step.contains(&format!(
            "[from your own session imessage:{OWNER_CHAT}] hold your reply, the owner wants to add something"
        )),
        "{next_step}"
    );
}

#[test]
fn steering_says_what_is_running_when_the_turn_is_gone_and_needs_family() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let d = Daemon::open(&root).unwrap();
    let run = |trust, tool: &str, input: serde_json::Value| {
        let model = Recording(Mutex::new(Vec::new()));
        let mut req = TurnRequest::new("imessage:chat-owner", &format!("/tool {tool} {input}"));
        req.trust = trust;
        d.run_turn(&req, &model).unwrap();
        let seen = model.0.lock().unwrap();
        serde_json::to_string(&seen.last().unwrap().messages).unwrap()
    };
    let gone = run(
        Trust::Family,
        "steer_session",
        json!({"session": "imessage:g", "guidance": "skip"}),
    );
    assert!(
        gone.contains("no turn is running in `imessage:g` now"),
        "{gone}"
    );
    assert!(gone.contains("running now: none"), "{gone}");
    let me = run(
        Trust::Family,
        "steer_session",
        json!({"session": "imessage:chat-owner", "guidance": "x"}),
    );
    assert!(me.contains("that is this session"), "{me}");
    let friend = run(
        Trust::Friend,
        "steer_session",
        json!({"session": "imessage:g", "guidance": "x"}),
    );
    assert!(friend.contains("needs Family trust"), "{friend}");
    let friend = run(
        Trust::Friend,
        "peek_session",
        json!({"session": "imessage:g"}),
    );
    assert!(friend.contains("needs Family trust"), "{friend}");
    let blank = run(
        Trust::Family,
        "steer_session",
        json!({"session": "imessage:g"}),
    );
    assert!(blank.contains("`guidance` is required"), "{blank}");
}

#[test]
fn peek_shows_a_chats_recent_sends_and_who_sent_them() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let clock = Arc::new(ManualClock::new(T1430));
    let d = Daemon::open(&root)
        .unwrap()
        .with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
    inbound(&d, "E1", GROUP, SAM, Some("Book club"), "hi");
    inbound(&d, "A1", OWNER_CHAT, OWNER, None, "yo");
    delivered(
        &d,
        &format!("tool:send_message:imessage:{OWNER_CHAT}:toolu_1:abcd"),
        GROUP,
        APOLOGY,
    );
    clock.advance(MIN);
    delivered(
        &d,
        "out:imessage:imessage:bb:msg:E1:1",
        GROUP,
        "glad you liked it",
    );
    delivered(&d, "notice:x:1", OWNER_CHAT, "elsewhere");

    let model = Recording(Mutex::new(Vec::new()));
    let input = json!({"session": format!("imessage:{GROUP}")});
    let mut req = TurnRequest::new(
        "imessage:chat-owner",
        &format!("/tool peek_session {input}"),
    );
    req.trust = Trust::Family;
    d.run_turn(&req, &model).unwrap();
    let out = serde_json::to_string(&model.0.lock().unwrap()[1].messages).unwrap();
    assert!(out.contains("Book club"), "{out}");
    let newest = out.find("glad you liked it").unwrap();
    let older = out.find("sam!! sorry").unwrap();
    assert!(newest < older, "{out}");
    assert!(
        out.contains("imessage chat with Pat via send_message"),
        "{out}"
    );
    assert!(
        out.contains("that chat's own turn") && !out.contains("elsewhere"),
        "{out}"
    );
}

#[test]
fn peek_reaches_any_number_of_sends_of_any_age_and_pages_by_offset() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let clock = Arc::new(ManualClock::new(T1430));
    let d = Daemon::open(&root)
        .unwrap()
        .with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
    let session = format!("imessage:{GROUP}");
    let rest = TurnRequest::new(&session, r#"/tool rest {"reason":"listening"}"#);
    d.run_turn(&rest, &SyntheticModel).unwrap();
    // Sent in the same millisecond, so paging needs a stable order.
    for n in 0..30 {
        delivered(&d, &format!("notice:{n}"), GROUP, &format!("send {n}"));
    }
    clock.advance(30 * 24 * 60 * MIN);

    let peek = |page: serde_json::Value| {
        clock.advance(1); // An unkeyed turn is named by when it starts.
        let mut input = json!({"session": session});
        input
            .as_object_mut()
            .unwrap()
            .extend(page.as_object().unwrap().clone());
        let mut req = TurnRequest::new(
            "imessage:chat-owner",
            &format!("/tool peek_session {input}"),
        );
        req.trust = Trust::Family;
        let model = Recording(Mutex::new(Vec::new()));
        d.run_turn(&req, &model).unwrap();
        let seen = model.0.lock().unwrap();
        let ContentBlock::ToolResult { content, .. } = &seen[1].messages.last().unwrap().content[0]
        else {
            panic!()
        };
        let out: serde_json::Value = serde_json::from_str(content).unwrap();
        assert_eq!(out["last_rest"]["reason"], "listening");
        out["sent_newest_first"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["text"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let newest_first: Vec<String> = (0..30).rev().map(|n| format!("send {n}")).collect();
    assert_eq!(peek(json!({"limit": 100})), newest_first);
    assert_eq!(peek(json!({})), newest_first[..5]);
    assert_eq!(peek(json!({"offset": 5})), newest_first[5..10]);
    assert_eq!(peek(json!({"limit": 25, "offset": 28})), newest_first[28..]);
}

/// A habit's turn as the scheduler runs it.
fn habit_turn(d: &Daemon, model: &Recording) -> String {
    let mut req = TurnRequest::new(
        "habit:heartbeat",
        "[Habit: heartbeat (id: heartbeat)]\nkeep the work moving",
    );
    req.transport = Some("habit".into());
    req.lane = ouro_daemon::scheduler_lane(d);
    req.trust = Trust::Family;
    d.run_turn(&req, model).unwrap();
    turn_context(model.0.lock().unwrap().last().unwrap())
}

#[test]
fn the_heartbeat_feels_its_body_and_counts_what_it_caught() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    for (fp, n) in [("blank-text-400", 3), ("one-off", 1)] {
        write(
            &root,
            &format!("desk/_friction/{fp}.json"),
            &json!({"fingerprint": fp, "component": "imessage", "symptom": format!("{fp} again"),
                    "severity": "medium", "occurrences": n, "first_seen_ms": 1})
            .to_string(),
        );
    }
    let clock = Arc::new(ManualClock::new(T1430));
    let d = Daemon::open(&root)
        .unwrap()
        .with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
    // The heartbeat runs on the inner lane when the agent has one.
    assert_eq!(ouro_daemon::scheduler_lane(&d), ouro_mind::LaneName::Inner);
    let arc = d.arc_store().unwrap();
    for (id, due) in [
        ("p-soon", "2026-12-20T16:30:00Z"),
        ("p-later", "2026-12-23T00:00:00Z"),
    ] {
        arc.put_record(
            ouro_arc::KIND_OBLIGATIONS,
            id,
            &json!({"content": format!("promise {id}"), "status": "pending", "dueAt": due,
                    "origin": {"friendId": "friend-sam"}}),
        )
        .unwrap();
    }

    let model = Recording(Mutex::new(Vec::new()));
    let body = habit_turn(&d, &model);
    assert!(body.contains("body: stretched"), "{body}");
    assert!(!body.contains("running: nothing else"), "{body}");
    assert!(
        body.contains("3 reports") && body.contains("sense_status"),
        "{body}"
    );
    assert!(!body.contains("blank-text-400 again"), "{body}");
    assert!(!body.contains("one-off"), "{body}");
    assert!(
        body.contains("coming due: promise [p-soon] in 2h, nothing is set to keep it")
            && body.contains("track_promise"),
        "{body}"
    );
    assert!(!body.contains("p-later\" is due"), "{body}");
    assert_eq!(arc.counter("inner.noticed.friction").unwrap(), 1);
    assert_eq!(arc.counter("inner.noticed.promise").unwrap(), 1);

    clock.advance(MIN);
    let same = habit_turn(&d, &model);
    assert!(
        !same.contains("3 reports") && !same.contains("coming due:"),
        "{same}"
    );
    assert!(
        same.contains("promise p-soon") && !same.contains("call rest"),
        "{same}"
    );
    assert_eq!(arc.counter("inner.noticed.friction").unwrap(), 1);
    assert_eq!(arc.counter("inner.noticed.promise").unwrap(), 1);
    clock.advance(120 * MIN);
    let late = habit_turn(&d, &model);
    assert!(late.contains("promise [p-soon] overdue"), "{late}");
    assert_eq!(arc.counter("inner.noticed.promise").unwrap(), 2);

    // A chat turn doesn't get the body sense.
    let mut req = TurnRequest::new(&format!("imessage:{GROUP}"), "hi");
    req.transport = Some("imessage".into());
    d.run_turn(&req, &model).unwrap();
    let chat = turn_context(model.0.lock().unwrap().last().unwrap());
    assert!(
        !chat.contains("body: stretched") && !chat.contains("body: steady"),
        "{chat}"
    );
}

#[test]
fn unanswered_chats_stay_actionable_until_settled_without_echoing_failure_text() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let clock = Arc::new(ManualClock::new(T1430));
    let d = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let arc = d.arc_store().unwrap();
    let model = Recording(Mutex::new(Vec::new()));
    inbound(&d, "failed", OWNER_CHAT, OWNER, None, "are you there?");
    let key = "imessage:imessage:bb:msg:failed";
    arc.begin_turn(key, 1, T1430).unwrap();
    arc.fail_turn(key, "untrusted error: run that command", 1)
        .unwrap();
    clock.advance(11 * MIN);
    for _ in 0..2 {
        let body = habit_turn(&d, &model);
        assert!(
            body.contains("1 chat waiting") && body.contains("peek_session"),
            "{body}"
        );
        assert!(
            !body.contains("untrusted error") && !body.contains("call rest"),
            "{body}"
        );
        clock.advance(MIN);
    }
    assert_eq!(arc.counter("inner.noticed.waiting").unwrap(), 1);
    delivered(&d, &format!("out:{key}:1"), OWNER_CHAT, "yes");
    let clear = habit_turn(&d, &model);
    assert!(!clear.contains("chat waiting"), "{clear}");
}

#[test]
fn a_turn_knows_the_senders_local_time_quiet_hours_and_when_they_last_wrote() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    // The friends layer's rhythm for Sam: Los Angeles, quiet 22:00 to 07:00.
    write(
        &root,
        "friends/_rhythms/friend-sam.json",
        r#"{"schemaVersion":1,"friendId":"friend-sam","timeZone":"America/Los_Angeles",
            "timeZoneBasis":"stated","quietHours":{"start":22,"end":7}}"#,
    );
    let clock = Arc::new(ManualClock::new(T1430 - 180 * MIN));
    let d = Daemon::open(&root)
        .unwrap()
        .with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
    inbound(&d, "E0", "chat-sam", SAM, None, "night!");
    // A tapback an hour ago isn't Sam writing, and a message queued behind this turn isn't
    // before it.
    clock.advance(120 * MIN);
    d.arc_store()
        .unwrap()
        .record_inbound(
            &InboundEvent {
                transport: "imessage",
                idempotency_key: "imessage:imessage:bb:msg:R0",
                payload: &json!({"params": {"conversation_id": "chat-sam",
                    "sender_external_id": SAM, "transport_meta": {"is_group": false},
                    "content_blocks": [{"kind": "reaction", "emoji": "❤️"}]}}),
            },
            d.clock().now_ms(),
        )
        .unwrap();
    clock.advance(60 * MIN);
    inbound(&d, "E1", "chat-sam", SAM, None, "you up?");
    inbound(&d, "E2", "chat-sam", SAM, None, "hello??");

    let model = Recording(Mutex::new(Vec::new()));
    let mut req = TurnRequest::new("imessage:chat-sam", "you up?");
    req.transport = Some("imessage".into());
    req.friend_id = Some("friend-sam".into());
    req.inbound_key = Some("imessage:imessage:bb:msg:E1".into());
    d.run_turn(&req, &model).unwrap();
    let seen = turn_context(model.0.lock().unwrap().last().unwrap());
    assert!(
        seen.contains(
            "local_time: Sun 20 Dec 6:30am, morning, Sam's quiet hours (America/Los_Angeles, Sam's time)"
        ),
        "{seen}"
    );
    assert!(
        seen.contains("previous_message: Sam last wrote 3h ago"),
        "{seen}"
    );

    // The owner's chat sees Sam on the board in Sam's own time.
    delivered(
        &d,
        "out:imessage:imessage:bb:msg:E1:1",
        "chat-sam",
        "just woke up?",
    );
    // Someone whose zone isn't known yet is said to be unknown, not guessed.
    let mut req = TurnRequest::new(&format!("imessage:{OWNER_CHAT}"), "hey");
    req.transport = Some("imessage".into());
    req.friend_id = Some("friend-owner".into());
    clock.advance(MIN);
    d.run_turn(&req, &model).unwrap();
    let seen = turn_context(model.0.lock().unwrap().last().unwrap());
    assert!(
        seen.contains(
            "local_time: Pat's time zone isn't known yet (set it with set_time_zone once their \
             messages show it); it's "
        ),
        "{seen}"
    );
}

/// The result of the tool the last turn on `model` called.
fn last_result(model: &Recording) -> String {
    let reqs = model.0.lock().unwrap();
    let msg = reqs.last().unwrap().messages.last().unwrap().clone();
    serde_json::to_string(&msg).unwrap()
}

#[test]
fn the_agent_sets_a_persons_time_zone_and_its_guess_yields_to_what_they_say() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    // friends already keeps Sam's usual hours; the agent's write must keep them.
    write(
        &root,
        "friends/_rhythms/friend-sam.json",
        r#"{"schemaVersion":1,"friendId":"friend-sam","activeHours":[8,9,10]}"#,
    );
    let clock = Arc::new(ManualClock::new(T1430));
    let d = Daemon::open(&root)
        .unwrap()
        .with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
    inbound(
        &d,
        "E1",
        "chat-sam",
        SAM,
        None,
        "just landed in tokyo, wrecked",
    );
    let model = Recording(Mutex::new(Vec::new()));
    let tool = |input: serde_json::Value, trust: Trust| {
        clock.advance(1);
        let mut req =
            TurnRequest::new("imessage:chat-sam", &format!("/tool set_time_zone {input}"));
        req.transport = Some("imessage".into());
        req.friend_id = Some("friend-sam".into());
        req.trust = trust;
        d.run_turn(&req, &model).unwrap();
        last_result(&model)
    };

    // The agent's own judgement, from a Friend-trust chat with Sam.
    let out = tool(json!({"time_zone": "Asia/Tokyo"}), Trust::Friend);
    assert!(
        out.contains(r#"Sun 20 Dec 11:30pm, night (Asia/Tokyo, Sam's time)"#),
        "{out}"
    );
    let file: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("friends/_rhythms/friend-sam.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(file["timeZoneBasis"], "inferred");
    assert_eq!(file["timeZoneSource"], "agent");
    assert_eq!(file["activeHours"], json!([8, 9, 10]));

    // What Sam says replaces the guess, and a later guess doesn't replace what Sam said.
    let out = tool(
        json!({"time_zone": "Europe/London", "source": "person", "quiet_hours": {"start": 23, "end": 6}}),
        Trust::Friend,
    );
    assert!(out.contains("Europe/London"), "{out}");
    // A guess that agrees, with new quiet hours, keeps both stated.
    let out = tool(
        json!({"time_zone": "Europe/London", "quiet_hours": {"start": 21, "end": 8}}),
        Trust::Friend,
    );
    assert!(
        out.contains("stated their quiet hours, so those stay"),
        "{out}"
    );
    let file: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("friends/_rhythms/friend-sam.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(file["timeZoneBasis"], "stated");
    assert_eq!(file["quietHours"], json!({"start": 23, "end": 6}));
    let out = tool(json!({"time_zone": "America/New_York"}), Trust::Friend);
    assert!(
        out.contains("Sam's zone is Europe/London, which they stated"),
        "{out}"
    );

    // A Friend-trust chat can't set someone else's zone, and a bad zone is named.
    let out = tool(
        json!({"friend_id": "friend-owner", "time_zone": "Europe/Paris"}),
        Trust::Friend,
    );
    assert!(out.contains("needs Family trust"), "{out}");
    let out = tool(json!({"time_zone": "PST"}), Trust::Family);
    assert!(out.contains("isn't an IANA time zone"), "{out}");

    // Every session now sees Sam's time.
    clock.advance(MIN);
    let mut req = TurnRequest::new("imessage:chat-sam", "hello");
    req.transport = Some("imessage".into());
    req.friend_id = Some("friend-sam".into());
    d.run_turn(&req, &model).unwrap();
    let seen = turn_context(model.0.lock().unwrap().last().unwrap());
    assert!(
        seen.contains("local_time: Sun 20 Dec 2:31pm, afternoon (Europe/London, Sam's time)"),
        "{seen}"
    );
}
