//! A person hears a job's news from their chat, not from a second notification turn.

use crate::common::*;
use ouro_arc::TurnStatus;
use ouro_core::exec::{ManualClock, Trust};
use ouro_sense_host::config::{SenseBinding, TransportBinding};
use ouro_sense_host::relay::RelayContext;
use ouro_sense_host::relay::{Handed, Relayed};
use ouro_sense_host::runner::TurnReply;
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn staged_photo(rig: &Rig, name: &str) -> ouro_sense_sdk::AttachmentRef {
    use base64::Engine;
    let staging = rig.dir.path().join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let path = staging.join(name);
    let bytes = base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+j8nEAAAAASUVORK5CYII=").unwrap();
    std::fs::write(&path, &bytes).unwrap();
    ouro_sense_sdk::AttachmentRef {
        handle: format!("attachment:chat-dm:{name}"),
        mime: "image/png".into(),
        bytes: bytes.len() as u64,
        name: Some(name.into()),
        path: Some(path.to_string_lossy().into()),
    }
}

#[test]
fn attachment_ids_do_not_read_another_chats_files_at_lower_trust() {
    let rig = rig_with(
        FnRunner::new(|_, _| TurnReply::Text("Synthetic photo received.".into())),
        |_| {},
    );
    let own = staged_photo(&rig, "own-photo.png");
    let private = staged_photo(&rig, "private-photo.png");
    let (client, _) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    for (chat, file) in [("own", own.clone()), ("private", private.clone())] {
        let mut message = inbound("chat-dm", chat, "alice-ext", chat, "Synthetic photo.");
        message.attachments = vec![file];
        client.send_inbound(&message).unwrap();
        assert!(rig.host.wait_idle(T));
    }
    assert!(
        rig.host
            .prepare_attachment_id(&own.handle, "chat-dm:own", Trust::Friend)
            .is_ok()
    );
    assert!(
        rig.host
            .prepare_attachment_id(&private.handle, "chat-dm:own", Trust::Friend)
            .unwrap_err()
            .contains("not visible")
    );
    assert!(
        rig.host
            .prepare_attachment_id(&private.handle, "chat-dm:own", Trust::Family)
            .is_ok()
    );
    client.shutdown();
}

#[test]
fn an_explicit_requester_does_not_inherit_another_speakers_admission() {
    let rig = rig_with(
        FnRunner::new(|_, _| TurnReply::Text("The synthetic source answer.".into())),
        |_| {},
    );
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    let mut source = inbound(
        "chat-dm",
        "c1",
        "alice-ext",
        "ask",
        "Synthetic group question.",
    );
    source.transport_meta =
        json!({"is_group":true, "admitted":true, "peer":true, "member_id":"alice-member"});
    client.send_inbound(&source).unwrap();
    assert!(rig.host.wait_idle(T));
    let named = rig
        .host
        .requester_in_chat("chat", "c1", "unknown-ext")
        .unwrap();
    assert!(named.transport_meta["admitted"].is_null());
    assert!(named.transport_meta["peer"].is_null());
    assert!(named.transport_meta["member_id"].is_null());
    assert_eq!(named.transport_meta["is_group"], true);
    let context = RelayContext {
        requester: Some(named),
        ..Default::default()
    };
    let handed = Handed {
        from: "scheduled:synthetic-job",
        text: "Synthetic private result.",
        in_reply_to: None,
        key: "unknown-requester",
    };
    assert_eq!(
        rig.host
            .relay_with("chat", "c1", &handed, Trust::Family, &context)
            .unwrap(),
        Relayed::NoRunningTurn
    );
    assert_eq!(rec.texts(), ["The synthetic source answer."]);
    client.shutdown();
}

#[test]
fn an_unconfirmed_direct_send_is_not_a_successful_handoff() {
    use ouro_arc::SideEffectAttempt;
    let rig = rig_with(
        FnRunner::new(|_, _| panic!("a prior direct send must be reconciled")),
        |_| {},
    );
    rig.store
        .begin_side_effect(
            &SideEffectAttempt {
                idempotency_key: "synthetic-direct-attempt",
                action: "outbound",
                digest: "synthetic",
                supports_idempotency: false,
                can_reconcile: false,
            },
            1,
        )
        .unwrap();
    let handed = Handed {
        from: "chat-dm:c1",
        text: "Synthetic pending send.",
        in_reply_to: None,
        key: "synthetic-direct-attempt",
    };
    assert_eq!(
        rig.host
            .relay("chat", "c1", &handed, Trust::Family)
            .unwrap(),
        Relayed::NoRunningTurn
    );
    assert!(!rig.host.was_handed("chat", handed.key).unwrap());
}

#[test]
fn nothing_but_the_chats_own_turn_can_write_there() {
    let sessions = Arc::new(Mutex::new(Vec::new()));
    let seen = sessions.clone();
    let rig = rig_with(
        FnRunner::new(move |req, _| {
            seen.lock().unwrap().push(req.session_id.clone());
            TurnReply::Text("One answer from the destination chat.".into())
        }),
        |_| {},
    );
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    for from in [
        "scheduled:job",
        "scheduled:reminder",
        "script:helper",
        "copy:stand-in",
        "a2a:peer",
    ] {
        let context = RelayContext {
            requester: Some(inbound("chat-dm", "c1", "alice-ext", "ask", "")),
            ..Default::default()
        };
        let handed = Handed {
            from,
            text: "Synthetic news, not a second answer.",
            in_reply_to: Some("ask"),
            key: from,
        };
        assert_eq!(
            rig.host
                .relay_with("chat", "c1", &handed, Trust::Family, &context)
                .unwrap(),
            Relayed::Handed
        );
        assert!(rig.host.wait_idle(T));
        assert_eq!(
            rig.host
                .relay_with("chat", "c1", &handed, Trust::Family, &context)
                .unwrap(),
            Relayed::AlreadyHanded
        );
    }
    assert_eq!(sessions.lock().unwrap().as_slice(), ["chat-dm:c1"; 5]);
    assert_eq!(
        rec.texts(),
        vec!["One answer from the destination chat."; 5]
    );
    client.shutdown();
}

#[test]
fn a_photo_reaches_a_friends_chat() {
    for running in [false, true] {
        let pictures = Arc::new(Mutex::new(Vec::new()));
        let seen = pictures.clone();
        let gate = Arc::new(Gate::default());
        let held = gate.clone();
        let rig = rig_with(
            FnRunner::new(move |req, _| {
                if running {
                    held.pass();
                }
                // Its file is read before it joins the turn.
                let mut guidance = req.cancel.take_guidance();
                if running {
                    let until = Instant::now() + T;
                    while guidance.is_empty() {
                        assert!(Instant::now() < until, "the photo never came");
                        std::thread::sleep(Duration::from_millis(10));
                        guidance = req.cancel.take_guidance();
                    }
                }
                let count =
                    req.media.len() + guidance.iter().map(|(_, media)| media.len()).sum::<usize>();
                let words = std::iter::once(req.text.clone())
                    .chain(guidance.into_iter().map(|(text, _)| text))
                    .collect::<Vec<_>>()
                    .join("\n");
                seen.lock().unwrap().push((count, words));
                TurnReply::Text("The chat received the synthetic photo.".into())
            }),
            |_| {},
        );
        let file = staged_photo(&rig, "synthetic-photo.png");
        let context = RelayContext {
            requester: Some(inbound("chat-dm", "c1", "bob-ext", "ask", "")),
            files: vec![file.clone()],
            ..Default::default()
        };
        let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
        assert!(client.wait_connected(T));
        if running {
            client
                .send_inbound(&inbound(
                    "chat-dm",
                    "c1",
                    "bob-ext",
                    "ask",
                    "Find the synthetic photo.",
                ))
                .unwrap();
            gate.wait_reached(1);
        }
        let handed = Handed {
            from: "copy:synthetic-photo",
            text: "The requested synthetic photo.",
            in_reply_to: Some("ask"),
            key: "synthetic-photo",
        };
        assert_eq!(
            rig.host
                .relay_with("chat", "c1", &handed, Trust::Family, &context)
                .unwrap(),
            Relayed::Handed
        );
        if running {
            gate.release();
        }
        assert!(rig.host.wait_idle(T));
        let seen = pictures.lock().unwrap();
        assert_eq!(seen[0].0, 1);
        assert!(
            seen[0].1.contains("attachment:chat-dm:synthetic-photo"),
            "{seen:?}"
        );
        assert_eq!(rec.texts(), ["The chat received the synthetic photo."]);
        client.shutdown();
    }
}

#[test]
fn what_was_left_returns_to_the_originating_chat_once() {
    use ouro_sense_host::relay::Left;
    let slot = Arc::new(Mutex::new(None));
    let host_slot: Arc<Mutex<Option<ouro_sense_host::host::Host>>> = slot.clone();
    let sessions = Arc::new(Mutex::new(Vec::new()));
    let seen = sessions.clone();
    let rig = rig_with(
        FnRunner::new(move |req, _| {
            seen.lock()
                .unwrap()
                .push((req.session_id.clone(), req.text.clone()));
            if req.session_id == "chat-dm:target" {
                let host = host_slot.lock().unwrap().as_ref().unwrap().clone();
                let left = [Left {
                    id: "synthetic-left".into(),
                    why: "The synthetic request is no longer needed.".into(),
                }];
                let key = req.inbound_key.as_deref().unwrap();
                assert!(
                    host.leave_handed(
                        key,
                        &[Left {
                            id: "unread".into(),
                            why: "No.".into()
                        }]
                    )
                    .is_err()
                );
                host.leave_handed(key, &left).unwrap();
                host.leave_handed(key, &left).unwrap();
                return TurnReply::Silent;
            }
            TurnReply::Text("The source chat's answer.".into())
        }),
        |_| {},
    );
    *slot.lock().unwrap() = Some(rig.host.clone());
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    client
        .send_inbound(&inbound(
            "chat-dm",
            "source",
            "alice-ext",
            "ask",
            "Find synthetic news.",
        ))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    let context = RelayContext {
        requester: Some(inbound("chat-dm", "target", "bob-ext", "target-ask", "")),
        ..Default::default()
    };
    let handed = Handed {
        from: "chat-dm:source",
        text: "Synthetic news.",
        in_reply_to: Some("target-ask"),
        key: "synthetic-left",
    };
    assert_eq!(
        rig.host
            .relay_with("chat", "target", &handed, Trust::Family, &context)
            .unwrap(),
        Relayed::Handed
    );
    assert!(rig.host.wait_idle(T));
    let seen = sessions.lock().unwrap();
    assert_eq!(
        seen.iter()
            .filter(|(session, _)| session == "chat-dm:source")
            .count(),
        2
    );
    assert!(seen.iter().any(|(session, text)| session == "chat-dm:source" && text.contains("no longer needed")), "{seen:?}");
    assert_eq!(rec.texts().len(), 2);
    client.shutdown();
    *slot.lock().unwrap() = None;
}

#[test]
fn what_is_handed_over_with_nobody_talking_starts_one_turn() {
    let heard = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&heard);
    let runner = FnRunner::new(move |req, _| {
        seen.lock()
            .unwrap()
            .push((req.session_id.clone(), req.text.clone()));
        TurnReply::Text("The synthetic bakery's van arrives at nine.".into())
    });
    let rig = rig_with(runner, |_| {});
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    client
        .send_inbound(&inbound(
            "chat-dm",
            "c1",
            "alice-ext",
            "ask",
            "When is the van?",
        ))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    let before = rec.texts().len();
    let line = Handed {
        from: "scheduled:synthetic-job",
        text: "Checked the synthetic dispatch sheet: nine.",
        in_reply_to: None,
        key: "synthetic-job-result",
    };
    assert_eq!(
        rig.host.relay("chat", "c1", &line, Trust::Family).unwrap(),
        Relayed::Handed
    );
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts().len(), before + 1);
    assert_eq!(
        rec.texts().last().unwrap(),
        "The synthetic bakery's van arrives at nine."
    );
    let heard = heard.lock().unwrap();
    assert_eq!(heard.len(), 2);
    assert_eq!(heard[1].0, "chat-dm:c1");
    assert!(heard[1].1.contains(line.text));
    assert_eq!(
        rig.host.relay("chat", "c1", &line, Trust::Family).unwrap(),
        Relayed::AlreadyHanded
    );
    assert_eq!(
        rig.store
            .turn_attempt("chat:chat-dm:relay:synthetic-job-result")
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Completed
    );
    client.shutdown();
}

#[test]
fn what_is_handed_over_mid_reply_is_read_before_the_next_step() {
    let gate = Arc::new(Gate::default());
    let held = Arc::clone(&gate);
    let reads = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&reads);
    let runner = FnRunner::new(move |req, _| {
        held.pass();
        let notes = req.cancel.take_steering();
        seen.lock().unwrap().extend(notes.clone());
        TurnReply::Text(format!("The chat's answer: {}", notes.join("\n")))
    });
    let rig = rig_with(runner, |_| {});
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    let person = inbound("chat-dm", "c1", "alice-ext", "ask", "When is the van?");
    client.send_inbound(&person).unwrap();
    gate.wait_reached(1);
    let h = Handed {
        from: "scheduled:van",
        text: "Checked: nine.",
        in_reply_to: None,
        key: "van-result",
    };
    assert_eq!(
        rig.host.relay("chat", "c1", &h, Trust::Family).unwrap(),
        Relayed::Handed
    );
    gate.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(reads.lock().unwrap().len(), 1);
    assert_eq!(rec.texts().len(), 1);
    assert!(rec.texts()[0].contains("Checked: nine."));
    client.shutdown();
}

/// Words a turn wrote before a tool call may be all it says. They tell only what it had read by
/// then, and only if they arrived.
#[test]
fn a_quiet_end_leaves_a_line_told_only_by_words_written_after_it() {
    use ouro_arc::ReminderRelay::{Delivered, Unconfirmed};
    use ouro_sense_sdk::{Capabilities, RpcError, code};
    for (writes_after, lost, expected) in [
        (true, false, Delivered),
        (false, false, Unconfirmed),
        (true, true, Unconfirmed),
    ] {
        let gate = Arc::new(Gate::default());
        let held = Arc::clone(&gate);
        let runner = FnRunner::new(move |req, on_delta| {
            if req.text != "When is the van?" {
                return TurnReply::Silent;
            }
            if !writes_after {
                on_delta("Checking the van.");
                on_delta(ouro_core::turn::STEP_END);
            }
            held.pass();
            assert_eq!(req.cancel.take_steering().len(), 1);
            if writes_after {
                on_delta("The van comes at nine.");
                on_delta(ouro_core::turn::STEP_END);
            }
            TurnReply::Silent
        });
        let rig = rig_with(runner, |_| {});
        let caps = Capabilities {
            streaming_edits: true,
            typing: true,
            ..text_caps()
        };
        let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
        assert!(client.wait_connected(T));
        let person = inbound("chat-dm", "c1", "alice-ext", "ask", "When is the van?");
        client.send_inbound(&person).unwrap();
        gate.wait_reached(1);
        let h = Handed {
            from: "scheduled:van",
            text: "Checked: nine.",
            in_reply_to: None,
            key: "van-result",
        };
        assert_eq!(
            rig.host.relay("chat", "c1", &h, Trust::Family).unwrap(),
            Relayed::Handed
        );
        if lost {
            let dropped = RpcError::new(code::UNCONFIRMED, "the line dropped");
            *rec.refusal.lock().unwrap() = Some(dropped);
        }
        gate.release();
        assert!(rig.host.wait_idle(T));
        let stands = rig
            .store
            .handed_line("chat:chat-dm:relay:van-result", "van-result");
        assert_eq!(
            stands.unwrap(),
            (expected, None),
            "writes after it: {writes_after}, lost: {lost}"
        );
        client.shutdown();
    }
}

/// A turn reads a handed line, saves its steps and dies. The line is told only if the attempt that
/// carries on says something, and otherwise it isn't lost with that turn.
#[test]
fn a_line_read_before_a_restart_is_not_called_told_by_a_turn_that_said_nothing() {
    use ouro_arc::ReminderRelay::{Delivered, Unconfirmed};
    use ouro_sense_sdk::Capabilities;
    let ends = |detail: &str| match detail {
        "rests" => TurnReply::Silent,
        "refuses" => TurnReply::Refused {
            reason: "safety".into(),
            already_sent: false,
        },
        "fails" => TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: "the model is gone".into(),
        },
        _ => TurnReply::Text("The van comes at nine.".into()),
    };
    // `told` is whether the first attempt wrote to the chat after reading the line.
    for (end, told, says, own_turns, expected) in [
        ("rests", false, false, 0, Unconfirmed),
        ("rests", false, true, 0, Delivered),
        ("answers", false, false, 0, Delivered),
        ("refuses", false, false, 1, Delivered),
        ("fails", false, false, 1, Delivered),
        ("rests", true, false, 0, Delivered),
        ("refuses", true, false, 0, Delivered),
        ("fails", true, false, 0, Delivered),
    ] {
        let (started, read) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
        let (reads, dies) = (Arc::clone(&started), Arc::clone(&read));
        let (attempts, own) = (Arc::new(Mutex::new(0)), Arc::new(Mutex::new(0)));
        let (tries, alone) = (Arc::clone(&attempts), Arc::clone(&own));
        let runner = FnRunner::new(move |req, on_delta| {
            if req.text.contains("Checked: nine.") {
                *alone.lock().unwrap() += 1;
                return TurnReply::Text("It comes at nine.".into());
            }
            let attempt = {
                let mut tries = tries.lock().unwrap();
                *tries += 1;
                *tries
            };
            if attempt == 1 {
                reads.pass();
                assert_eq!(req.cancel.take_steering().len(), 1);
                dies.pass();
                panic!("the daemon died");
            }
            if says {
                on_delta("The van comes at nine.");
                on_delta(ouro_core::turn::STEP_END);
            }
            ends(end)
        });
        let rig = rig_with(runner, |_| {});
        let caps = || Capabilities {
            streaming_edits: true,
            typing: true,
            ..text_caps()
        };
        let (client, _) = connect(&rig.host, "chat", "tok-chat", caps());
        assert!(client.wait_connected(T));
        let person = inbound("chat-dm", "c1", "alice-ext", "ask", "When is the van?");
        client.send_inbound(&person).unwrap();
        started.wait_reached(1);
        let h = Handed {
            from: "scheduled:van",
            text: "Checked: nine.",
            in_reply_to: None,
            key: "van-result",
        };
        assert_eq!(
            rig.host.relay("chat", "c1", &h, Trust::Family).unwrap(),
            Relayed::Handed
        );
        started.release();
        read.wait_reached(1);
        let line = "chat:chat-dm:relay:van-result";
        let turn = "chat:chat-dm:ask";
        rig.host.turn_saved(turn);
        if told {
            rig.host.turn_wrote("chat-dm:c1");
        }
        assert_eq!(rig.store.joined_turn(line).unwrap().as_deref(), Some(turn));
        read.release();
        assert!(rig.host.wait_idle(T));

        // The sense comes back, and with it the turn and the line that waits for its end.
        client.shutdown();
        wait_for("the sense to go", || !rig.host.is_connected("chat"));
        let (client, _) = connect(&rig.host, "chat", "tok-chat", caps());
        wait_for("the line to be settled", || {
            let turn = rig.store.turn_attempt(line).unwrap();
            turn.is_some_and(|t| t.status == TurnStatus::Completed)
        });
        assert!(rig.host.wait_idle(T));
        let case = format!("{end}, told before: {told}, says something first: {says}");
        // A turn that failed for good is answered for by another run.
        assert!(*attempts.lock().unwrap() >= 2, "{case}");
        assert_eq!(*own.lock().unwrap(), own_turns, "{case}");
        let stands = rig.store.handed_line(line, "van-result").unwrap();
        assert_eq!(stands, (expected, None), "{case}");
        client.shutdown();
    }
}

#[test]
fn a_line_that_opens_a_turn_is_told_by_what_it_says_on_the_way() {
    use ouro_arc::ReminderRelay::{Delivered, Unconfirmed};
    use ouro_sense_sdk::Capabilities;
    for (says, dies, expected) in [
        (true, false, Delivered),
        (true, true, Delivered),
        (false, true, Unconfirmed),
        (false, false, Unconfirmed),
    ] {
        let died = std::sync::atomic::AtomicBool::new(!dies);
        let runner = FnRunner::new(move |req, on_delta| {
            if req.text == "Hello" {
                return TurnReply::Text("Hi!".into());
            }
            let again = died.swap(true, std::sync::atomic::Ordering::SeqCst);
            if says && again != dies {
                on_delta("The van comes at nine.");
                on_delta(ouro_core::turn::STEP_END);
            }
            assert!(again, "the daemon died");
            TurnReply::Silent
        });
        let rig = rig_with(runner, |_| {});
        let caps = Capabilities {
            streaming_edits: true,
            typing: true,
            ..text_caps()
        };
        let (client, _) = connect(&rig.host, "chat", "tok-chat", caps.clone());
        assert!(client.wait_connected(T));
        let person = inbound("chat-dm", "c1", "alice-ext", "hello", "Hello");
        client.send_inbound(&person).unwrap();
        assert!(rig.host.wait_idle(T));
        let h = Handed {
            from: "scheduled:van",
            text: "Checked: nine.",
            in_reply_to: None,
            key: "van-result",
        };
        assert_eq!(
            rig.host.relay("chat", "c1", &h, Trust::Family).unwrap(),
            Relayed::Handed
        );
        assert!(rig.host.wait_idle(T));
        let line = "chat:chat-dm:relay:van-result";
        client.shutdown();
        wait_for("the sense to go", || !rig.host.is_connected("chat"));
        let (client, _) = connect(&rig.host, "chat", "tok-chat", caps);
        wait_for("the line to be settled", || {
            let turn = rig.store.turn_attempt(line).unwrap();
            turn.is_some_and(|t| t.status == TurnStatus::Completed)
        });
        assert!(rig.host.wait_idle(T));
        let stands = rig.store.handed_line(line, "van-result").unwrap();
        assert_eq!(stands, (expected, None), "says: {says}, dies: {dies}");
        client.shutdown();
    }
}

/// A turn that stands still goes on at once and reads the handed line again. If it had told the
/// line, it stays told however the next attempt ends.
#[test]
fn a_line_told_before_a_turn_stood_still_stays_told() {
    use ouro_arc::ReminderRelay::{Delivered, Unconfirmed};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    for (told, fails, expected) in [
        (true, false, Delivered),
        (true, true, Delivered),
        (false, false, Unconfirmed),
    ] {
        let stuck = Arc::new(Gate::default());
        let sticks = Arc::clone(&stuck);
        let flag = || Arc::new(AtomicBool::new(false));
        let (started, read, wrote) = (flag(), flag(), flag());
        let (starts, reads, writes) = (Arc::clone(&started), Arc::clone(&read), Arc::clone(&wrote));
        let (tries, own) = (AtomicUsize::new(0), Arc::new(AtomicUsize::new(0)));
        let alone = Arc::clone(&own);
        let runner = FnRunner::new(move |req, _| {
            if req.text.contains("Checked: nine.") {
                alone.fetch_add(1, SeqCst);
                return TurnReply::Text("It comes at nine.".into());
            }
            let attempt = tries.fetch_add(1, SeqCst) + 1;
            if attempt == 1 {
                starts.store(true, SeqCst);
                while req.cancel.steering_len() == 0 {
                    req.cancel.beat();
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(req.cancel.take_steering().len(), 1);
                reads.store(true, SeqCst);
                while !writes.load(SeqCst) {
                    req.cancel.beat();
                    std::thread::sleep(Duration::from_millis(5));
                }
                sticks.pass();
                return TurnReply::Silent;
            }
            if attempt == 2 {
                assert_eq!(req.cancel.take_steering().len(), 1);
            }
            match fails {
                true => TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: "the model is gone".into(),
                },
                false => TurnReply::Silent,
            }
        });
        // Its runner asks no model, so to the host its turns are always getting ready.
        let rig = rig_with(runner, |c| c.ready_stall_ms = 500);
        let (client, _) = connect(&rig.host, "chat", "tok-chat", text_caps());
        assert!(client.wait_connected(T));
        let person = inbound("chat-dm", "c1", "alice-ext", "ask", "When is the van?");
        client.send_inbound(&person).unwrap();
        wait_for("the turn to start", || started.load(SeqCst));
        let h = Handed {
            from: "scheduled:van",
            text: "Checked: nine.",
            in_reply_to: None,
            key: "van-result",
        };
        assert_eq!(
            rig.host.relay("chat", "c1", &h, Trust::Family).unwrap(),
            Relayed::Handed
        );
        wait_for("the line to be read", || read.load(SeqCst));
        if told {
            rig.host.turn_wrote("chat-dm:c1");
        }
        wrote.store(true, SeqCst);
        let line = "chat:chat-dm:relay:van-result";
        wait_for("the line to be settled", || {
            let turn = rig.store.turn_attempt(line).unwrap();
            turn.is_some_and(|t| t.status == TurnStatus::Completed)
        });
        assert!(rig.host.wait_idle(T));
        stuck.release();
        let case = format!("told: {told}, then fails: {fails}");
        assert_eq!(own.load(SeqCst), 0, "{case}");
        let stands = rig.store.handed_line(line, "van-result").unwrap();
        assert_eq!(stands, (expected, None), "{case}");
        client.shutdown();
    }
}

/// A turn reads a line and loses its model. If it wrote to the chat in between, it may have told
/// the line, so the line waits for it to be tried again, and gets its own turn if it is given up.
#[test]
fn a_line_read_before_an_outage_is_told_by_one_turn() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    for (wrote, answers, turns) in [(true, true, 0), (true, false, 1), (false, true, 1)] {
        let case = format!("wrote: {wrote}, answers: {answers}");
        let (reading, read) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
        let (reads, goes) = (Arc::clone(&reading), Arc::clone(&read));
        let own = Arc::new(AtomicUsize::new(0));
        let alone = Arc::clone(&own);
        let asked = AtomicUsize::new(0);
        let runner = FnRunner::new(move |req, _| {
            if req.text.contains("Checked: nine.") {
                alone.fetch_add(1, SeqCst);
                return TurnReply::Text("It comes at nine.".into());
            }
            if asked.fetch_add(1, SeqCst) == 0 {
                reads.pass();
                assert_eq!(req.cancel.take_steering().len(), 1);
                goes.pass();
            } else if answers {
                return TurnReply::Text("At nine.".into());
            }
            TurnReply::Failed {
                retryable: true,
                outage: true,
                detail: "the provider is down".into(),
            }
        });
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let rig = rig_on(clock.clone(), runner, |_| {});
        let (client, _) = connect(&rig.host, "chat", "tok-chat", text_caps());
        assert!(client.wait_connected(T));
        let person = inbound("chat-dm", "c1", "alice-ext", "ask", "When is the van?");
        client.send_inbound(&person).unwrap();
        reading.wait_reached(1);
        let h = Handed {
            from: "scheduled:van",
            text: "Checked: nine.",
            in_reply_to: None,
            key: "van-result",
        };
        assert_eq!(
            rig.host.relay("chat", "c1", &h, Trust::Family).unwrap(),
            Relayed::Handed
        );
        reading.release();
        read.wait_reached(1);
        if wrote {
            rig.host.turn_wrote("chat-dm:c1");
        }
        read.release();
        let settled = || {
            let turn = rig.store.turn_attempt("chat:chat-dm:relay:van-result");
            (turn.unwrap()).is_some_and(|t| t.status == TurnStatus::Completed)
        };
        assert!(rig.host.wait_idle(T));
        assert_eq!(settled(), !wrote, "{case}: before the turn is tried again");
        wait_for("the line to be settled", || {
            clock.advance(60_000);
            rig.host.poll_outage_replays();
            assert!(rig.host.wait_idle(T));
            settled()
        });
        assert_eq!(own.load(SeqCst), turns, "{case}");
        client.shutdown();
    }
}

/// A turn that had read a handed line can end after a restart without asking the model. The line
/// then gets a turn of its own.
#[test]
fn a_line_read_before_a_restart_outlives_a_turn_that_ends_without_the_model() {
    use ouro_arc::ReminderRelay::Delivered;
    use ouro_sense_sdk::protocol::ContentBlock;
    let heard = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&heard);
    let runner = FnRunner::new(move |req, _| {
        seen.lock().unwrap().push(req.text.clone());
        TurnReply::Text("The van comes at nine.".into())
    });
    let rig = rig_with(runner.clone(), |_| {});
    let mut heart = inbound("chat-dm", "c1", "alice-ext", "heart", "");
    heart.content_blocks = vec![ContentBlock::Reaction {
        target_external_id: "m1".into(),
        name: "heart".into(),
    }];
    let turn = "chat:chat-dm:heart";
    let payload = json!({"sense_id": "chat", "key": turn, "params": heart});
    let event = ouro_arc::InboundEvent {
        transport: "chat-dm",
        idempotency_key: turn,
        payload: &payload,
    };
    let person = inbound("chat-dm", "c1", "alice-ext", "hello", "Hello");
    let (client, _) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    client.send_inbound(&person).unwrap();
    assert!(rig.host.wait_idle(T));
    client.shutdown();

    let now = ouro_sense_sdk::now_ms();
    rig.store.record_inbound(&event, now).unwrap();
    rig.store.begin_turn(turn, 3, now).unwrap();
    ouro_arc::save_pause_beside_db(rig.dir.path(), true, 1).unwrap();
    let h = Handed {
        from: "scheduled:van",
        text: "Checked: nine.",
        in_reply_to: None,
        key: "van-result",
    };
    assert_eq!(
        rig.host.relay("chat", "c1", &h, Trust::Family).unwrap(),
        Relayed::Handed
    );
    assert!(rig.host.wait_idle(T));
    let line = "chat:chat-dm:relay:van-result";
    rig.host.shutdown();
    rig.store.join_turn(turn, line, now).unwrap();
    ouro_arc::save_pause_beside_db(rig.dir.path(), false, 2).unwrap();

    let rig = reopen(rig, runner);
    let (client, _) = connect(&rig.host, "chat", "tok-chat", text_caps());
    wait_for("the line to be settled", || {
        let turn = rig.store.turn_attempt(line).unwrap();
        turn.is_some_and(|t| t.status == TurnStatus::Completed)
    });
    assert!(rig.host.wait_idle(T));
    let heard = heard.lock().unwrap();
    let own = heard.iter().filter(|text| text.contains("Checked: nine."));
    assert_eq!(own.count(), 1, "{heard:?}");
    let stands = rig.store.handed_line(line, "van-result").unwrap();
    assert_eq!(stands, (Delivered, None));
    client.shutdown();
}

#[test]
fn different_trust_gets_a_turn_of_its_own() {
    let gate = Arc::new(Gate::default());
    let held = Arc::clone(&gate);
    let turns = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&turns);
    let runner = FnRunner::new(move |req, _| {
        if req.text == "When is the van?" {
            held.pass();
            assert!(req.cancel.take_steering().is_empty());
        }
        seen.lock()
            .unwrap()
            .push((req.sender.effective, req.text.clone()));
        TurnReply::Text("One answer from this chat.".into())
    });
    let rig = rig_with(runner, |_| {});
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    client
        .send_inbound(&inbound(
            "chat-dm",
            "c1",
            "alice-ext",
            "ask",
            "When is the van?",
        ))
        .unwrap();
    gate.wait_reached(1);
    let h = Handed {
        from: "scheduled:van",
        text: "Checked: nine.",
        in_reply_to: None,
        key: "van-result",
    };
    rig.host.relay("chat", "c1", &h, Trust::Friend).unwrap();
    gate.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        turns
            .lock()
            .unwrap()
            .iter()
            .map(|t| t.0)
            .collect::<Vec<_>>(),
        [Trust::Family, Trust::Friend]
    );
    assert_eq!(rec.texts().len(), 2);
    client.shutdown();
}

#[test]
fn a_result_in_a_group_is_for_whoever_asked_not_whoever_spoke_last() {
    let heard = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&heard);
    let runner = FnRunner::new(move |req, _| {
        seen.lock()
            .unwrap()
            .push((req.sender.external_id.clone(), req.sender.effective));
        TurnReply::Text("The chat answers.".into())
    });
    let rig = rig_with(runner, |_| {});
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    let mut asker = inbound("chat-dm", "c1", "alice-ext", "alice", "Check the van.");
    asker.transport_meta = json!({"is_group":true});
    client.send_inbound(&asker).unwrap();
    assert!(rig.host.wait_idle(T));
    let mut last = inbound("chat-dm", "c1", "bob-ext", "bob", "I will bring bread.");
    last.transport_meta = json!({"is_group":true});
    client.send_inbound(&last).unwrap();
    assert!(rig.host.wait_idle(T));
    let h = Handed {
        from: "scheduled:van",
        text: "Checked: nine.",
        in_reply_to: Some("alice"),
        key: "van-result",
    };
    let context = RelayContext {
        requester: Some(asker),
        seen_at: Some(json!({"dispatch":"2026-12-29T04:00:00Z"})),
        ..Default::default()
    };
    rig.host
        .relay_with("chat", "c1", &h, Trust::Friend, &context)
        .unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        heard.lock().unwrap().last().unwrap(),
        &("alice-ext".into(), Trust::Friend)
    );
    assert_eq!(rec.texts().len(), 3);
    client.shutdown();
}

#[test]
fn a_habits_post_to_a_group_with_nobody_named_still_goes_out() {
    let heard = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&heard);
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let rig = rig_with(
        FnRunner::new(move |req, _| {
            if req.sender.external_id == "alice-ext" {
                held.pass();
            }
            let mut told = vec![req.text.clone()];
            told.extend(req.cancel.take_guidance().into_iter().map(|(text, _)| text));
            (seen.lock().unwrap()).push((req.sender.external_id.clone(), told.join("\n")));
            TurnReply::Text("The chat answers.".into())
        }),
        |_| {},
    );
    let (client, _rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    let say = |who: &str, key: &str| {
        let mut said = inbound("chat-dm", "c1", who, key, "Hello all.");
        said.transport_meta = json!({"is_group":true});
        client.send_inbound(&said).unwrap();
    };
    let post = |key: &'static str| {
        let handed = Handed {
            from: "habit:weekly",
            text: "The bins go out tonight.",
            in_reply_to: None,
            key,
        };
        rig.host
            .relay_with(
                "chat",
                "c1",
                &handed,
                Trust::Family,
                &RelayContext::default(),
            )
            .unwrap()
    };
    say("bob-ext", "bob");
    assert!(rig.host.wait_idle(T));
    assert_eq!(post("quiet"), Relayed::NoRunningTurn);
    assert_eq!(heard.lock().unwrap().len(), 1, "no turn is made for bob");

    say("alice-ext", "alice");
    gate.wait_reached(1);
    assert_eq!(post("busy"), Relayed::Handed);
    gate.release();
    assert!(rig.host.wait_idle(T));
    let heard = heard.lock().unwrap();
    assert!(heard[1..].iter().all(|(who, _)| who == "alice-ext"));
    assert!(
        heard[1..]
            .iter()
            .any(|(_, text)| text.contains("The bins go out tonight."))
    );
    client.shutdown();
}

#[test]
fn another_chat_keeps_the_source_person_not_the_last_group_speaker() {
    let heard = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&heard);
    let rig = rig_with(
        FnRunner::new(move |req, _| {
            seen.lock().unwrap().push((
                req.session_id.clone(),
                req.sender.external_id.clone(),
                req.sender.effective,
            ));
            TurnReply::Text("Synthetic chat-owned answer.".into())
        }),
        |_| {},
    );
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    let source = inbound(
        "chat-dm",
        "source",
        "alice-ext",
        "source-ask",
        "Tell the group.",
    );
    client.send_inbound(&source).unwrap();
    assert!(rig.host.wait_idle(T));
    for (who, thread) in [("alice-ext", "old-alice-thread"), ("bob-ext", "bob-thread")] {
        let mut message = inbound("chat-dm", "group", who, thread, "Synthetic group message.");
        message.thread_id = Some(thread.into());
        message.transport_meta = json!({"is_group":true});
        client.send_inbound(&message).unwrap();
        assert!(rig.host.wait_idle(T));
    }
    let original = rig.host.relay_requester("chat-dm:source").unwrap().unwrap();
    let requester = rig
        .host
        .requester_for_chat("chat", "group", &original)
        .unwrap();
    let requester = requester.expect("who the group's news is for");
    assert!(requester.thread_id.is_none());
    let context = RelayContext {
        requester: Some(requester),
        origin: Some(original),
        ..Default::default()
    };
    let handed = Handed {
        from: "chat-dm:source",
        text: "Synthetic group result.",
        in_reply_to: None,
        key: "different-chat-result",
    };
    assert_eq!(
        rig.host
            .relay_with("chat", "group", &handed, Trust::Friend, &context)
            .unwrap(),
        Relayed::Handed
    );
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        heard.lock().unwrap().last().unwrap(),
        &("chat-dm:group".into(), "alice-ext".into(), Trust::Friend)
    );
    assert_eq!(rec.texts().len(), 4);
    let named = rig
        .host
        .requester_in_chat("chat", "group", "bob-ext")
        .unwrap();
    let override_handoff = Handed {
        from: "chat-dm:source",
        text: "Synthetic explicitly addressed result.",
        in_reply_to: None,
        key: "explicit-different-chat-result",
    };
    rig.host
        .relay_with(
            "chat",
            "group",
            &override_handoff,
            Trust::Family,
            &RelayContext {
                requester: Some(named),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        heard.lock().unwrap().last().unwrap(),
        &("chat-dm:group".into(), "bob-ext".into(), Trust::Friend)
    );
    assert_eq!(rec.texts().len(), 5);
    client.shutdown();
}

#[test]
fn it_lands_in_the_thread_it_answers_on_each_app() {
    for app in ["imessage", "teams", "telegram", "mail", "a2a"] {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&heard);
        let runner = FnRunner::new(move |req, _| {
            seen.lock()
                .unwrap()
                .push((req.session_id.clone(), req.text.clone()));
            TurnReply::Text("The thread's own answer.".into())
        });
        let rig = rig_with_friends(
            runner,
            |c| {
                c.senses = vec![SenseBinding::new(
                    app,
                    "tok-chat",
                    vec![TransportBinding {
                        transport: app.into(),
                        trust_ceiling: Trust::Family,
                    }],
                    true,
                )];
            },
            vec![friend("alice", Trust::Family, app, "alice-ext")],
        );
        let (client, rec) = connect(&rig.host, app, "tok-chat", text_caps());
        assert!(client.wait_connected(T));
        let mut person = inbound(app, "c1", "alice-ext", "ask", "When is the van?");
        person.thread_id = Some("thread-7".into());
        let h = Handed {
            from: "scheduled:van",
            text: "Checked: nine.",
            in_reply_to: Some("msg-7"),
            key: "van-result",
        };
        let context = RelayContext {
            requester: Some(person),
            thread_id: Some("thread-7".into()),
            ..Default::default()
        };
        let relayed = rig
            .host
            .relay_with(app, "c1", &h, Trust::Family, &context)
            .unwrap();
        // Another agent's quiet chat and a mailbox still get what's sent as it is.
        if matches!(app, "mail" | "a2a") {
            assert_eq!(relayed, Relayed::NoRunningTurn, "{app}");
            assert!(!rig.host.was_handed(app, h.key).unwrap(), "{app}");
            client.shutdown();
            continue;
        }
        assert_eq!(relayed, Relayed::Handed, "{app}");
        assert!(rig.host.wait_idle(T));
        let expected = if ouro_arc::UNIFIED_THREAD_TRANSPORTS.contains(&app) {
            format!("{app}:c1")
        } else {
            format!("{app}:c1#thread-7")
        };
        assert_eq!(heard.lock().unwrap()[0].0, expected);
        assert_eq!(rec.texts(), ["The thread's own answer."]);
        let out = rec.outbound.lock().unwrap();
        assert_eq!(out[0].in_reply_to.as_deref(), Some("msg-7"));
        client.shutdown();
    }
}

#[test]
fn another_app_uses_the_same_persons_directory_identity() {
    let mut alice = friend("alice", Trust::Family, "chat-dm", "alice-ext");
    alice
        .external_ids
        .push(ouro_sense_host::friends::ExternalId {
            provider: "teams".into(),
            external_id: "alice-teams".into(),
            tenant_id: None,
        });
    let heard = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&heard);
    let rig = rig_with_friends(
        FnRunner::new(move |req, _| {
            seen.lock()
                .unwrap()
                .push((req.session_id.clone(), req.sender.external_id.clone()));
            TurnReply::Text("Synthetic cross-app answer.".into())
        }),
        |c| {
            c.senses.push(SenseBinding::new(
                "teams",
                "tok-teams",
                vec![TransportBinding {
                    transport: "teams".into(),
                    trust_ceiling: Trust::Family,
                }],
                true,
            ));
        },
        vec![alice, friend("bob", Trust::Friend, "teams", "bob-teams")],
    );
    let (source_client, _) = connect(&rig.host, "chat", "tok-chat", text_caps());
    let (target_client, rec) = connect(&rig.host, "teams", "tok-teams", text_caps());
    assert!(source_client.wait_connected(T));
    assert!(target_client.wait_connected(T));
    let source = inbound(
        "chat-dm",
        "source",
        "alice-ext",
        "source-ask",
        "Tell the other app.",
    );
    source_client.send_inbound(&source).unwrap();
    assert!(rig.host.wait_idle(T));
    let mut last = inbound(
        "teams",
        "group",
        "bob-teams",
        "bob-message",
        "Synthetic group message.",
    );
    last.transport_meta = json!({"is_group":true});
    target_client.send_inbound(&last).unwrap();
    assert!(rig.host.wait_idle(T));
    let original = rig.host.relay_requester("chat-dm:source").unwrap().unwrap();
    let requester = rig
        .host
        .requester_for_chat("teams", "group", &original)
        .unwrap()
        .unwrap();
    let handed = Handed {
        from: "chat-dm:source",
        text: "Synthetic cross-app result.",
        in_reply_to: None,
        key: "cross-app-result",
    };
    rig.host
        .relay_with(
            "teams",
            "group",
            &handed,
            Trust::Friend,
            &RelayContext {
                requester: Some(requester),
                origin: Some(original),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        heard.lock().unwrap().last().unwrap(),
        &("teams:group".into(), "alice-teams".into())
    );
    assert_eq!(rec.texts().len(), 2);
    source_client.shutdown();
    target_client.shutdown();
}

#[test]
fn it_reaches_a_chat_nobody_has_written_in() {
    let runner = FnRunner::new(|req, _| {
        assert_eq!(req.sender.external_id, "bob-ext");
        assert_eq!(req.sender.effective, Trust::Friend);
        assert!(req.text.contains("doesn't say when this was true"));
        TurnReply::Text("The new chat's answer.".into())
    });
    let rig = rig_with(runner, |_| {});
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    let person = rig
        .host
        .requester_in_chat("chat", "new", "bob-ext")
        .unwrap();
    let h = Handed {
        from: "scheduled:van",
        text: "Checked: nine.",
        in_reply_to: None,
        key: "van-result",
    };
    rig.host
        .relay_with(
            "chat",
            "new",
            &h,
            Trust::Family,
            &RelayContext {
                requester: Some(person),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), ["The new chat's answer."]);
    client.shutdown();
}

#[test]
fn a_family_habit_starts_a_friends_turn_in_a_friends_chat() {
    let runner = FnRunner::new(|req, _| {
        assert_eq!(req.sender.effective, Trust::Friend);
        assert_eq!(req.session_id, "chat-dm:c1");
        TurnReply::Text("The chat's habit news.".into())
    });
    let rig = rig_with(runner.clone(), |_| {});
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    let h = Handed {
        from: "habit:synthetic",
        text: "The synthetic van is ready.",
        in_reply_to: None,
        key: "habit-news",
    };
    let person = rig.host.requester_in_chat("chat", "c1", "bob-ext").unwrap();
    rig.host
        .relay_with(
            "chat",
            "c1",
            &h,
            Trust::Family,
            &RelayContext {
                requester: Some(person),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), ["The chat's habit news."]);
    assert!(runner.left_out.lock().unwrap().is_empty());
    client.shutdown();
}

#[test]
fn a_pause_or_a_restart_gives_it_once() {
    let heard = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&heard);
    let runner = FnRunner::new(move |req, _| {
        seen.lock().unwrap().push(req.text.clone());
        TurnReply::Text("The chat's recovered answer.".into())
    });
    let rig = rig_with(runner.clone(), |_| {});
    ouro_arc::save_pause_beside_db(rig.dir.path(), true, 1).unwrap();
    let person = rig
        .host
        .requester_in_chat("chat", "c1", "alice-ext")
        .unwrap();
    let context = RelayContext {
        requester: Some(person),
        seen_at: Some(json!({"dispatch":"2026-12-29T04:00:00Z"})),
        ran: vec!["synthetic_dispatch".into()],
        ..Default::default()
    };
    let h = Handed {
        from: "scheduled:van",
        text: "Checked: nine.",
        in_reply_to: Some("msg-7"),
        key: "van-result",
    };
    rig.host
        .relay_with("chat", "c1", &h, Trust::Family, &context)
        .unwrap();
    assert!(rig.host.wait_idle(T));
    assert!(heard.lock().unwrap().is_empty());
    rig.host.shutdown();
    ouro_arc::save_pause_beside_db(rig.dir.path(), false, 2).unwrap();
    let rig = reopen(rig, runner);
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    assert!(rig.host.wait_idle(T));
    assert_eq!(heard.lock().unwrap().len(), 1);
    assert!(heard.lock().unwrap()[0].contains("2026-12-29T04:00:00Z"));
    assert_eq!(rec.texts(), ["The chat's recovered answer."]);
    assert_eq!(
        rig.host
            .relay_with("chat", "c1", &h, Trust::Family, &context)
            .unwrap(),
        Relayed::AlreadyHanded
    );
    client.shutdown();
}

fn teams_too(c: &mut ouro_sense_host::config::HostConfig) {
    c.senses.push(SenseBinding::new(
        "teams",
        "tok-teams",
        vec![TransportBinding {
            transport: "teams".into(),
            trust_ceiling: Trust::Family,
        }],
        true,
    ));
}

#[test]
fn a_message_to_another_app_is_for_the_person_there_and_a_group_that_knows_nobody_has_none() {
    let rig = rig_with_friends(
        FnRunner::new(|_, _| TurnReply::Text("Synthetic answer.".into())),
        teams_too,
        vec![
            friend("alice", Trust::Family, "chat-dm", "alice-ext"),
            friend("bob", Trust::Friend, "teams", "bob-teams"),
        ],
    );
    let (client, _) = connect(&rig.host, "teams", "tok-teams", text_caps());
    assert!(client.wait_connected(T));
    let mut group = inbound(
        "teams",
        "group",
        "bob-teams",
        "b1",
        "Synthetic group words.",
    );
    group.transport_meta = json!({"is_group":true});
    client.send_inbound(&group).unwrap();
    client
        .send_inbound(&inbound(
            "teams",
            "bobs",
            "bob-teams",
            "b2",
            "Synthetic words.",
        ))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    let alice = inbound("chat-dm", "source", "alice-ext", "ask", "Tell Bob.");
    let there = |chat: &str| rig.host.requester_for_chat("teams", chat, &alice).unwrap();
    assert_eq!(there("bobs").unwrap().sender_external_id, "bob-teams");
    assert!(there("group").is_none());
    assert!(there("nobody-wrote-here").is_none());
    client.shutdown();
}

struct Vouching {
    known: bool,
    sent: Recorder,
}

impl ouro_sense_sdk::SenseHandler for Vouching {
    fn outbound(
        &self,
        p: ouro_sense_sdk::OutboundParams,
    ) -> Result<ouro_sense_sdk::DeliveryReceipt, ouro_sense_sdk::RpcError> {
        ouro_sense_sdk::SenseHandler::outbound(&self.sent, p)
    }
    fn execute_action(&self, r: &ouro_sense_sdk::ActionRequest) -> ouro_sense_sdk::ActionResult {
        ouro_sense_sdk::ActionResult::ok(&r.request_id, json!({"known": self.known}))
    }
}

#[test]
fn news_reaches_a_person_only_the_sense_vouches_for() {
    for known in [true, false] {
        let rig = rig_with(
            FnRunner::new(|_, _| TurnReply::Text("The colleague's news.".into())),
            |_| {},
        );
        let handler = Arc::new(Vouching {
            known,
            sent: Recorder::default(),
        });
        let mut caps = text_caps();
        caps.actions = vec!["person.vouch".into()];
        let host = rig.host.clone();
        let client = ouro_sense_sdk::SenseClient::start(
            ouro_sense_sdk::ClientConfig::new("chat", "tok-chat", caps),
            Arc::new(
                move || -> std::io::Result<ouro_sense_sdk::transport::Connection> {
                    let (plugin_end, host_end) = ouro_sense_sdk::transport::duplex();
                    let host = host.clone();
                    std::thread::spawn(move || host.serve_connection(host_end));
                    Ok(plugin_end)
                },
            ),
            handler.clone(),
            Arc::new(ouro_core::telemetry::MemorySink::default()),
        );
        assert!(client.wait_connected(T));
        let context = RelayContext {
            requester: Some(inbound("chat-dm", "c9", "colleague-ext", "ask", "")),
            ..Default::default()
        };
        let handed = Handed {
            from: "scheduled:synthetic-job",
            text: "Synthetic result.",
            in_reply_to: None,
            key: "colleague-news",
        };
        let relayed = rig
            .host
            .relay_with("chat", "c9", &handed, Trust::Family, &context)
            .unwrap();
        assert!(rig.host.wait_idle(T));
        if known {
            assert_eq!(relayed, Relayed::Handed);
            assert_eq!(handler.sent.texts(), ["The colleague's news."]);
        } else {
            assert_eq!(relayed, Relayed::NoRunningTurn);
            assert!(handler.sent.texts().is_empty());
        }
        client.shutdown();
    }
}

#[test]
fn news_read_by_a_turn_that_stops_for_a_yes_is_still_told() {
    let gate = Arc::new(Gate::default());
    let held = Arc::clone(&gate);
    let turns = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&turns);
    let rig = rig_with(
        FnRunner::new(move |req, _| {
            seen.lock().unwrap().push(req.text.clone());
            if req.text.contains("Checked: nine.") {
                return TurnReply::Text("It comes at nine.".into());
            }
            held.pass();
            assert_eq!(req.cancel.take_steering().len(), 1);
            TurnReply::NeedsApproval(ouro_sense_host::runner::ApprovalPrompt {
                checkpoint_id: "cp1".into(),
                digest: "dig1".into(),
                summary: "Run `deploy`".into(),
                min_trust: Trust::Friend,
                expires_at_ms: u64::MAX / 4,
            })
        }),
        |_| {},
    );
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    client
        .send_inbound(&inbound("chat-dm", "c1", "alice-ext", "ask", "Deploy it."))
        .unwrap();
    gate.wait_reached(1);
    let h = Handed {
        from: "scheduled:van",
        text: "Checked: nine.",
        in_reply_to: None,
        key: "van-result",
    };
    assert_eq!(
        rig.host.relay("chat", "c1", &h, Trust::Family).unwrap(),
        Relayed::Handed
    );
    gate.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(turns.lock().unwrap().len(), 2, "{turns:?}");
    assert!(
        rec.texts().contains(&"It comes at nine.".to_string()),
        "{:?}",
        rec.texts()
    );
    client.shutdown();
}

#[test]
fn leaving_out_a_callers_message_and_a_chats_settles_both() {
    use ouro_sense_host::relay::Left;
    let slot = Arc::new(Mutex::new(None));
    let host_slot: Arc<Mutex<Option<ouro_sense_host::host::Host>>> = slot.clone();
    let told = Arc::new(Mutex::new(Vec::new()));
    let seen = told.clone();
    let rig = rig_with(
        FnRunner::new(move |req, _| {
            if req.session_id != "chat-dm:target" {
                seen.lock().unwrap().push(req.text.clone());
                return TurnReply::Text("Understood.".into());
            }
            let host = host_slot.lock().unwrap().as_ref().unwrap().clone();
            let id = ["from-call", "from-chat"]
                .into_iter()
                .find(|id| req.text.contains(id))
                .unwrap();
            let left = [Left {
                id: id.into(),
                why: "Synthetic reason.".into(),
            }];
            host.leave_handed(req.inbound_key.as_deref().unwrap(), &left)
                .unwrap();
            TurnReply::Silent
        }),
        |_| {},
    );
    *slot.lock().unwrap() = Some(rig.host.clone());
    let (client, _) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    for (key, origin) in [
        ("from-call", inbound("phone", "call", "+15550100", "c", "")),
        (
            "from-chat",
            inbound("chat-dm", "source", "alice-ext", "s", ""),
        ),
    ] {
        let handed = Handed {
            from: "synthetic-source",
            text: "Synthetic news.",
            in_reply_to: None,
            key,
        };
        let context = RelayContext {
            requester: Some(inbound("chat-dm", "target", "bob-ext", "t", "")),
            origin: Some(origin),
            ..Default::default()
        };
        rig.host
            .relay_with("chat", "target", &handed, Trust::Family, &context)
            .unwrap();
        assert!(rig.host.wait_idle(T));
    }
    let told = told.lock().unwrap();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("Synthetic reason."), "{told:?}");
    client.shutdown();
    *slot.lock().unwrap() = None;
}
