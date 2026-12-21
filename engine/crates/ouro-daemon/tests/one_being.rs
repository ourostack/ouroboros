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
    CancelToken, Clock, ManualClock, ModelError, ModelExecutor, ModelRequest, ModelStream, Trust,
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
    assert!(body.contains("body (your inner turn"), "{body}");
    assert!(body.contains("- running: nothing else"), "{body}");
    assert!(
        body.contains("- repeated friction: imessage: blank-text-400 again (reported 3 times) [blank-text-400]"),
        "{body}"
    );
    assert!(!body.contains("one-off"), "{body}");
    assert!(
        body.contains("- about to bite: promise \"promise p-soon\" is due in 2h"),
        "{body}"
    );
    assert!(!body.contains("p-later\" is due"), "{body}");
    assert_eq!(arc.counter("inner.noticed.friction").unwrap(), 1);
    assert_eq!(arc.counter("inner.noticed.promise").unwrap(), 1);

    // A chat turn doesn't get the body sense.
    let mut req = TurnRequest::new(&format!("imessage:{GROUP}"), "hi");
    req.transport = Some("imessage".into());
    d.run_turn(&req, &model).unwrap();
    let chat = turn_context(model.0.lock().unwrap().last().unwrap());
    assert!(!chat.contains("body (your inner turn"), "{chat}");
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
