use ouro_sense_sdk::testing::{MockHost, PATIENCE};
use ouro_sense_sdk::{
    ActionAuthorize, ActionName, ActionRequest, ComposedUi, ContentBlock, Decision, Frame,
    HealthStatus, HostMeta, Limits, NullSink, OffsetFile, OutboundKind, OutboundParams,
    SenseHandler, UiAction, UiStyle, method,
};
use sense_telegram::update::{ParsedUpdate, encode_approval_callback, parse_update};
use sense_telegram::webhook::Offset;
use sense_telegram::{
    OutboundConfig, ShutdownSignal, TelegramApi, TelegramApiConfig, TelegramConfig,
    TelegramHandler, TelegramSense,
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use patience::until;

type CallLog = Arc<Mutex<Vec<(String, Value)>>>;

#[path = "../../../test-support/patience.rs"]
#[allow(clippy::panic)]
mod patience;
#[path = "../../paused-tests.rs"]
mod paused_tests;
mod received;
#[path = "../../reset-tests.rs"]
mod reset_tests;

#[test]
fn a_paused_agent_still_answers_on_telegram() {
    let (tg, calls) = start_mock_tg().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let host = paused_tests::host(dir.path(), "telegram", "telegram", "4242");
    let mut cfg = TelegramConfig::webhook("123:BOTTOKEN", "127.0.0.1:0", "hook");
    cfg.api_root = format!("http://{tg}");
    cfg.allow_loopback_http = true;
    let sense = TelegramSense::start(
        cfg,
        paused_tests::TOKEN,
        Arc::new(paused_tests::connector(&host)),
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(paused_tests::WAIT));
    let url = format!("http://{}/webhook", sense.local_addr().unwrap());
    let say = |id: &str, text: &str| {
        let id: u64 = id.parse().unwrap();
        let update = json!({"update_id": id, "message": {
            "message_id": id, "date": 1_700_000_000, "text": text,
            "from": {"id": 4242, "is_bot": false}, "chat": {"id": 8888, "type": "private"}}});
        ureq::post(&url)
            .set("X-Telegram-Bot-Api-Secret-Token", "hook")
            .send_string(&update.to_string())
            .unwrap();
    };
    let sent = || format!("{:?}", calls.lock().unwrap());
    paused_tests::check(&host, "telegram", "8888", say, sent);
    sense.stop();
    host.shutdown();
}

#[test]
fn resets_leave_telegram_answering() {
    reset_tests::check_resets("reset_fixture");
}

#[test]
#[ignore = "runs in a subprocess with the fatal panic hook"]
fn reset_fixture() {
    ouro_sense_sdk::version_asked("sense-telegram", env!("OURO_BUILD_COMMIT"));
    let (tg_addr, _) = start_mock_tg().unwrap();
    let (_host, connector) = MockHost::new("reset-test", Limits::default(), true);
    let mut cfg = TelegramConfig::webhook("123:BOTTOKEN", "127.0.0.1:0", "secret");
    cfg.api_root = format!("http://{tg_addr}");
    cfg.allow_loopback_http = true;
    let sense =
        TelegramSense::start(cfg, "reset-test", Arc::new(connector), Arc::new(NullSink)).unwrap();
    reset_tests::fixture_ready(sense.local_addr().unwrap());
    sense.stop();
}

fn start_mock_tg() -> std::io::Result<(std::net::SocketAddr, CallLog)> {
    let server = tiny_http::Server::http("127.0.0.1:0").map_err(std::io::Error::other)?;
    let addr = server
        .server_addr()
        .to_ip()
        .ok_or_else(|| std::io::Error::other("no ip"))?;
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let calls_c = Arc::clone(&calls);
    std::thread::spawn(move || {
        let mut ids = 777..;
        for mut req in server.incoming_requests() {
            let url = req.url().to_string();
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            let parsed = serde_json::from_str::<Value>(&body).unwrap_or(Value::Null);
            calls_c
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((url.clone(), parsed));
            let resp = if url.ends_with("/sendMessage") {
                json!({"ok": true, "result": {"message_id": ids.next()}}).to_string()
            } else {
                json!({"ok": true, "result": true}).to_string()
            };
            let _ = req.respond(tiny_http::Response::from_string(resp));
        }
    });
    Ok((addr, calls))
}

/// Without it, a group whose newest event is a reaction or a button can pass for a private chat.
#[test]
fn a_reaction_and_a_button_say_what_kind_of_chat_they_came_from() {
    let chat = json!({"id": 500, "type": "supergroup"});
    let reaction = json!({"update_id": 1, "message_reaction": {
        "chat": chat, "message_id": 10, "user": {"id": 99},
        "new_reaction": [{"type": "emoji", "emoji": "\u{1f44d}"}],
    }});
    let button = json!({"update_id": 2, "callback_query": {
        "id": "cq-1", "from": {"id": 99}, "data": "yes",
        "message": {"message_id": 10, "chat": chat},
    }});
    for update in [reaction, button] {
        let ParsedUpdate::Inbound { params, .. } = parse_update(&update, 1000).unwrap() else {
            panic!("expected an inbound event: {update}");
        };
        assert_eq!(params.transport_meta["chat_type"], "supergroup");
    }
}

#[test]
fn parses_callback_approval_and_atomic_offset_store_fails_loud_on_corruption() {
    let cb = encode_approval_callback(Decision::Granted, "req-9", "abcdef1234");
    let upd = json!({
        "update_id": 42,
        "callback_query": {
            "id": "cq-1",
            "from": {"id": 99},
            "data": cb,
            "message": {"message_id": 10, "chat": {"id": 500}}
        }
    });
    let ParsedUpdate::Inbound { params, .. } = parse_update(&upd, 1000).unwrap() else {
        panic!("expected inbound approval answer");
    };
    assert_eq!(
        params.content_blocks,
        vec![ContentBlock::ApprovalAnswer {
            request_id: "req-9".into(),
            digest: "abcdef1234".into(),
            decision: Decision::Granted,
        }]
    );

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("offset.json");
    let store = OffsetFile::<Offset>::new(path.clone());
    assert!(store.load().unwrap().is_none());
    let next_update_id = 105;
    store.save(&Offset { next_update_id }).unwrap();
    assert_eq!(store.load().unwrap().unwrap().next_update_id, 105);
    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "{\"nextUpdateId\":105}\n");
    // Corrupt file must fail loud instead of silently resetting to 0.
    std::fs::write(&path, "{not-valid-json").unwrap();
    assert!(store.load().is_err());
}

#[test]
fn a_forum_topic_places_a_message_and_a_reply_only_names_what_it_answers() {
    let inbound = |msg: serde_json::Value| {
        let mut msg = msg;
        msg["chat"] = json!({"id": -100, "type": "supergroup"});
        msg["from"] = json!({"id": 99});
        msg["text"] = json!("hi");
        let upd = json!({"update_id": 7, "message": msg});
        let ParsedUpdate::Inbound { params, .. } = parse_update(&upd, 1000).unwrap() else {
            panic!("expected inbound message");
        };
        (
            params.thread_id,
            params.transport_meta.get("reply_to").cloned(),
        )
    };
    // A plain reply stays in the chat and names the message it answers.
    assert_eq!(
        inbound(json!({"message_id": 5, "reply_to_message": {"message_id": 3}})),
        (None, Some(json!({"message_id": "3"})))
    );
    // In a topic, the reply to the topic's first message is only Telegram marking the topic.
    assert_eq!(
        inbound(
            json!({"message_id": 6, "message_thread_id": 2, "is_topic_message": true,
            "reply_to_message": {"message_id": 2}})
        ),
        (Some("2".into()), None)
    );
    assert_eq!(
        inbound(
            json!({"message_id": 8, "message_thread_id": 2, "is_topic_message": true,
            "reply_to_message": {"message_id": 6}})
        ),
        (Some("2".into()), Some(json!({"message_id": "6"})))
    );
    // A thread id outside a forum topic places nothing.
    assert_eq!(
        inbound(json!({"message_id": 9, "message_thread_id": 4})),
        (None, None)
    );
}

#[test]
fn a_button_answer_goes_to_the_cards_topic_or_main_chat() {
    let (tg_addr, tg_calls) = start_mock_tg().unwrap();
    let (host, connector) = MockHost::new("tok-tg", Limits::default(), true);
    let mut cfg = TelegramConfig::webhook("123:BOTTOKEN", "127.0.0.1:0", "tg-hook-secret");
    cfg.api_root = format!("http://{tg_addr}");
    cfg.allow_loopback_http = true;
    let sense =
        TelegramSense::start(cfg, "tok-tg", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    let listen = sense.local_addr().unwrap();

    for (index, topic_flag, expected_thread) in [
        (0, Some(true), Some("42")),
        (1, Some(false), None),
        (2, None, None),
    ] {
        let card = OutboundParams {
            meta: host.meta(),
            idempotency_key: format!("card-{index}"),
            transport: "telegram".into(),
            conversation_id: "-100".into(),
            thread_id: expected_thread.map(str::to_string),
            in_reply_to: None,
            kind: OutboundKind::Message,
            stream_id: None,
            text: String::new(),
            composed_ui: Some(ComposedUi {
                title: "Approve?".into(),
                body: "Confirm action".into(),
                facts: vec![],
                actions: vec![UiAction {
                    id: "request".into(),
                    label: "Approve".into(),
                    style: UiStyle::Primary,
                    approval_digest: Some("digest".into()),
                }],
            }),
            attachments: vec![],
            asked_by: None,
        };
        assert!(host.push(method::OUTBOUND, &card, Some(60 + index)));
        assert!(matches!(
            host.next(),
            Some(Frame::Response { outcome: Ok(_), .. })
        ));
        let callback = {
            let calls = tg_calls.lock().unwrap();
            let (_, body) = calls
                .iter()
                .rev()
                .find(|(url, body)| {
                    url.ends_with("/sendMessage") && body["reply_markup"].is_object()
                })
                .unwrap();
            body["reply_markup"]["inline_keyboard"][0][0]["callback_data"].clone()
        };
        let mut message = json!({
            "message_id": 777 + index,
            "chat": {"id": -100, "type": "supergroup"},
            "message_thread_id": 42
        });
        if let Some(flag) = topic_flag {
            message["is_topic_message"] = json!(flag);
        }
        let update = json!({
            "update_id": 1000 + index,
            "callback_query": {
                "id": format!("cq-{index}"),
                "from": {"id": 99},
                "data": callback,
                "message": message
            }
        });
        let response = ureq::post(&format!("http://{listen}/webhook"))
            .set("X-Telegram-Bot-Api-Secret-Token", "tg-hook-secret")
            .send_string(&update.to_string())
            .unwrap();
        assert_eq!(response.status(), 200);
        let Frame::Request { params, .. } = host.next_method(method::INBOUND).unwrap() else {
            panic!("expected inbound button press");
        };
        assert_eq!(params["content_blocks"][0]["kind"], "approval_answer");
        assert_eq!(params["thread_id"].as_str(), expected_thread);

        let answer = OutboundParams {
            idempotency_key: format!("answer-{index}"),
            thread_id: params["thread_id"].as_str().map(str::to_string),
            text: format!("Answer {index}"),
            composed_ui: None,
            ..card
        };
        assert!(host.push(method::OUTBOUND, &answer, Some(70 + index)));
        assert!(matches!(
            host.next(),
            Some(Frame::Response { outcome: Ok(_), .. })
        ));
        let calls = tg_calls.lock().unwrap();
        let (_, body) = calls
            .iter()
            .find(|(url, body)| {
                url.ends_with("/sendMessage") && body["text"] == format!("Answer {index}")
            })
            .unwrap();
        assert_eq!(body["chat_id"], -100);
        assert_eq!(
            body.get("message_thread_id").and_then(Value::as_i64),
            expected_thread.map(|_| 42)
        );
    }
    sense.stop();
}

#[test]
fn telegram_sense_webhook_auth_inline_keyboard_streaming_and_authorized_delete() {
    let (tg_addr, tg_calls) = start_mock_tg().unwrap();
    let (host, connector) = MockHost::new("tok-tg", Limits::default(), true);
    let mut cfg = TelegramConfig::webhook("123:BOTTOKEN", "127.0.0.1:0", "tg-hook-secret");
    cfg.api_root = format!("http://{tg_addr}");
    cfg.allow_loopback_http = true;
    let sense =
        TelegramSense::start(cfg, "tok-tg", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    let listen = sense.local_addr().unwrap();

    // Wrong webhook secret returns 401.
    let unauth = ureq::post(&format!("http://{listen}/webhook"))
        .set("X-Telegram-Bot-Api-Secret-Token", "bad")
        .send_string("{}");
    assert!(matches!(unauth, Err(ureq::Error::Status(401, _))));

    // Authenticated inbound reaches host.
    let update = json!({
        "update_id": 1001,
        "message": {
            "message_id": 55,
            "date": 1700000000,
            "from": {"id": 4242, "is_bot": false},
            "chat": {"id": 8888, "type": "private"},
            "text": "ping telegram"
        }
    });
    let resp = ureq::post(&format!("http://{listen}/webhook"))
        .set("X-Telegram-Bot-Api-Secret-Token", "tg-hook-secret")
        .send_string(&update.to_string())
        .unwrap();
    assert_eq!(resp.status(), 200);

    let frame = host
        .next_method(method::INBOUND)
        .expect("inbound message should reach host");
    let Frame::Request { params, .. } = frame else {
        panic!("expected request");
    };
    assert_eq!(params["transport"], "telegram");
    assert_eq!(params["conversation_id"], "8888");
    assert_eq!(params["sender_external_id"], "4242");

    // Outbound Composed UI renders inline_keyboard with approval digest callback.
    let out = OutboundParams {
        asked_by: None,
        meta: host.meta(),
        idempotency_key: "tg-out-1".into(),
        transport: "telegram".into(),
        conversation_id: "8888".into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: String::new(),
        composed_ui: Some(ComposedUi {
            title: "Approve send?".into(),
            body: "Confirm action".into(),
            facts: vec![],
            actions: vec![
                UiAction {
                    id: "ap1".into(),
                    label: "Approve".into(),
                    style: UiStyle::Primary,
                    approval_digest: Some("deadbeef".into()),
                },
                UiAction {
                    id: "ap1".into(),
                    label: "Deny".into(),
                    style: UiStyle::Destructive,
                    approval_digest: Some("deadbeef".into()),
                },
            ],
        }),
        attachments: vec![],
    };
    assert!(host.push(method::OUTBOUND, &out, Some(60)));
    assert!(matches!(
        host.next(),
        Some(Frame::Response {
            id: 60,
            outcome: Ok(_)
        })
    ));

    // Consequential channel.delete action executes ONLY after host sends matching ActionAuthorize.
    let del_req = ActionRequest {
        meta: host.meta(),
        request_id: "del-1".into(),
        action: ActionName::ChannelDelete,
        args: json!({"conversation_id": "8888", "message_id": "777"}),
        deadline: ouro_sense_sdk::now_ms() + 60_000,
    };
    let digest = del_req.digest();
    assert!(host.push(method::ACTION_REQUEST, &del_req, None));
    let auth = ActionAuthorize {
        meta: host.meta(),
        request_id: "del-1".into(),
        decision: Decision::Granted,
        approval_digest: Some(digest),
        expires_at: ouro_sense_sdk::now_ms() + 60_000,
    };
    assert!(host.push(method::ACTION_AUTHORIZE, &auth, None));
    let res = host
        .next_method(method::ACTION_RESULT)
        .expect("channel.delete should produce ActionResult after authorization");
    let Frame::Notification { params, .. } = res else {
        panic!("expected notification");
    };
    assert_eq!(params["status"], "ok");

    let calls = tg_calls.lock().unwrap();
    assert!(calls.iter().any(
        |(u, b)| u.ends_with("/sendMessage") && b["reply_markup"]["inline_keyboard"].is_array()
    ));
    assert!(
        calls
            .iter()
            .any(|(u, b)| u.ends_with("/deleteMessage") && b["message_id"] == 777)
    );
    drop(calls);

    // Stream start -> final triggers editMessageText cleanly.
    let s1 = OutboundParams {
        asked_by: None,
        meta: host.meta(),
        idempotency_key: "tg-st-1".into(),
        transport: "telegram".into(),
        conversation_id: "8888".into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::StreamStart,
        stream_id: Some("tg-s1".into()),
        text: "Drafting".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(host.push(method::OUTBOUND, &s1, Some(61)));
    assert!(matches!(
        host.next(),
        Some(Frame::Response {
            id: 61,
            outcome: Ok(_)
        })
    ));
    // A few more words, too few to edit at once, still show while the writer pauses.
    let more = OutboundParams {
        idempotency_key: "tg-st-1b".into(),
        kind: OutboundKind::StreamUpdate,
        text: "Drafting it.".into(),
        ..s1.clone()
    };
    assert!(host.push(method::OUTBOUND, &more, Some(610)));
    assert!(matches!(
        host.next(),
        Some(Frame::Response {
            id: 610,
            outcome: Ok(_)
        })
    ));
    let shown = |text: &str| {
        let calls = tg_calls.lock().unwrap();
        calls
            .iter()
            .any(|(u, b)| u.ends_with("/editMessageText") && b["text"] == text)
    };
    let start = std::time::Instant::now();
    while !shown("Drafting it.") && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(shown("Drafting it."), "the rest shows without a final");
    let s2 = OutboundParams {
        asked_by: None,
        meta: host.meta(),
        idempotency_key: "tg-st-2".into(),
        transport: "telegram".into(),
        conversation_id: "8888".into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::StreamFinal,
        stream_id: Some("tg-s1".into()),
        text: "Final Telegram reply.".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(host.push(method::OUTBOUND, &s2, Some(62)));
    assert!(matches!(
        host.next(),
        Some(Frame::Response {
            id: 62,
            outcome: Ok(_)
        })
    ));
    assert!(
        tg_calls
            .lock()
            .unwrap()
            .iter()
            .any(|(u, b)| u.ends_with("/editMessageText") && b["text"] == "Final Telegram reply.")
    );

    // 64-char SHA-256 digest approval card round-trips WITHOUT truncation and Deny stays Denied.
    let full_sha = "a".repeat(64);
    let big_ui = OutboundParams {
        asked_by: None,
        meta: host.meta(),
        idempotency_key: "tg-sha-1".into(),
        transport: "telegram".into(),
        conversation_id: "8888".into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: String::new(),
        composed_ui: Some(ComposedUi {
            title: "Approve?".into(),
            body: "Full SHA256 test".into(),
            facts: vec![],
            actions: vec![
                UiAction {
                    id: "approve".into(),
                    label: "Approve".into(),
                    style: UiStyle::Primary,
                    approval_digest: Some(full_sha.clone()),
                },
                UiAction {
                    id: "deny".into(),
                    label: "Deny".into(),
                    style: UiStyle::Secondary,
                    approval_digest: Some(full_sha.clone()),
                },
            ],
        }),
        attachments: vec![],
    };
    assert!(host.push(method::OUTBOUND, &big_ui, Some(63)));
    assert!(matches!(
        host.next(),
        Some(Frame::Response {
            id: 63,
            outcome: Ok(_)
        })
    ));
    let deny_cb_data = {
        let calls = tg_calls.lock().unwrap();
        let (_, body) = calls
            .iter()
            .rev()
            .find(|(u, b)| {
                u.ends_with("/sendMessage") && b["reply_markup"]["inline_keyboard"].is_array()
            })
            .expect("sendMessage with inline_keyboard");
        body["reply_markup"]["inline_keyboard"][0][1]["callback_data"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(
        deny_cb_data.len() <= 64 && deny_cb_data.starts_with("ouro:tok:"),
        "expected tokenized callback_data <= 64 bytes, got `{deny_cb_data}`"
    );
    let cb_upd = json!({
        "update_id": 1002,
        "callback_query": {
            "id": "cq-sha",
            "from": {"id": 4242},
            "data": deny_cb_data,
            "message": {"message_id": 777, "chat": {"id": 8888}}
        }
    });
    let cb_resp = ureq::post(&format!("http://{listen}/webhook"))
        .set("X-Telegram-Bot-Api-Secret-Token", "tg-hook-secret")
        .send_string(&cb_upd.to_string())
        .unwrap();
    assert_eq!(cb_resp.status(), 200);
    let cb_frame = host
        .next_method(method::INBOUND)
        .expect("resolved approval callback should reach host");
    let Frame::Request { params: cbp, .. } = cb_frame else {
        panic!("expected request");
    };
    assert_eq!(cbp["content_blocks"][0]["kind"], "approval_answer");
    assert_eq!(cbp["content_blocks"][0]["decision"], "denied");
    assert_eq!(cbp["content_blocks"][0]["digest"], full_sha);

    sense.stop();
}

/// A person can answer any part of a long message, so its receipt names them all.
#[test]
fn a_long_message_names_every_part_it_went_out_as() {
    let (addr, _calls) = start_mock_tg().unwrap();
    let api = TelegramApi::new(TelegramApiConfig {
        bot_token: "123:abc".into(),
        api_root: format!("http://{addr}"),
        allow_loopback_http: true,
        timeout: Duration::from_secs(5),
    });
    let cfg = OutboundConfig {
        max_chars: 40,
        ..OutboundConfig::default()
    };
    let handler = TelegramHandler::new(
        Arc::new(api.unwrap()),
        cfg,
        Arc::new(NullSink),
        Arc::new(ShutdownSignal::default()),
    );
    let send = |kind, key: &str, text: &str| {
        let sent = handler.outbound(OutboundParams {
            asked_by: None,
            meta: HostMeta {
                nonce: "n".into(),
                seq: 1,
            },
            idempotency_key: key.into(),
            transport: "telegram".into(),
            conversation_id: "8888".into(),
            thread_id: None,
            in_reply_to: None,
            kind,
            stream_id: (kind != OutboundKind::Message).then(|| "s1".into()),
            text: text.into(),
            composed_ui: None,
            attachments: vec![],
        });
        let sent = sent.unwrap();
        (sent.external_message_id, sent.other_message_ids)
    };
    let long = "First part of the reply is here.\n\nSecond part of the reply follows.";
    let named = |first: &str, rest: &str| (first.to_string(), vec![rest.to_string()]);
    assert_eq!(send(OutboundKind::Message, "k1", long), named("777", "778"));
    send(OutboundKind::StreamStart, "k2", "First");
    assert_eq!(
        send(OutboundKind::StreamFinal, "k3", long),
        named("779", "780")
    );
}

#[test]
fn a_refused_poll_is_reported_and_clears_once_telegram_hands_over_messages() {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let refuses = Arc::new(AtomicBool::new(true));
    let refuses_now = Arc::clone(&refuses);
    std::thread::spawn(move || {
        for request in server.incoming_requests() {
            let (status, body) = if refuses_now.load(Ordering::SeqCst) {
                // A proxy can say what it was asked for, and that holds the token.
                let asked = request.url();
                let why = format!("Conflict: terminated by other getUpdates request ({asked})");
                (409, json!({"ok": false, "description": why}))
            } else {
                std::thread::sleep(Duration::from_millis(20));
                (200, json!({"ok": true, "result": []}))
            };
            let answer = tiny_http::Response::from_string(body.to_string());
            let _ = request.respond(answer.with_status_code(status));
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let (_host, connector) = MockHost::new("tok-tg", Limits::default(), true);
    let mut cfg = TelegramConfig::long_poll("123:BOTTOKEN", dir.path().join("offset"));
    cfg.api_root = format!("http://{addr}");
    cfg.allow_loopback_http = true;
    let sense =
        TelegramSense::start(cfg, "tok-tg", Arc::new(connector), Arc::new(NullSink)).unwrap();
    let reaches = |want: HealthStatus| {
        let deadline = std::time::Instant::now() + PATIENCE;
        while sense.client().health().0 != want && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        sense.client().health()
    };
    let (status, detail) = reaches(HealthStatus::Error);
    assert_eq!(status, HealthStatus::Error);
    let detail = detail.unwrap();
    assert!(detail.contains("Conflict"), "{detail}");
    assert!(detail.contains("<bot token>"), "{detail}");
    assert!(!detail.contains("BOTTOKEN"), "{detail}");
    refuses.store(false, Ordering::SeqCst);
    assert_eq!(reaches(HealthStatus::Running).0, HealthStatus::Running);
}

/// Other chats' messages, with files or without, don't wait for a file to go up. The same chat's
/// do, so it reads in the order it was written.
#[test]
fn a_file_going_up_holds_up_no_other_message() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (going, is_going) = std::sync::mpsc::channel::<()>();
    let released = Arc::new(Mutex::new(Some(released)));
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let (mut s, released, going) = (s.unwrap(), Arc::clone(&released), going.clone());
            std::thread::spawn(move || {
                let (mut seen, mut buf) = (Vec::new(), [0; 4_096]);
                while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = s.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    seen.extend_from_slice(&buf[..n]);
                }
                if String::from_utf8_lossy(&seen).contains("/sendDocument ") {
                    let first = released.lock().unwrap().take();
                    let _ = going.send(());
                    let _ = first.map(|r| r.recv());
                }
                let body = json!({"ok": true, "result": {"message_id": 5}}).to_string();
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                // Read to the end, so closing doesn't reset what was just written.
                let _ = s.shutdown(std::net::Shutdown::Write);
                let _ = s.read_to_end(&mut Vec::new());
            });
        }
    });
    let (host, connector) = MockHost::new("tok-tg", Limits::default(), true);
    let mut cfg = TelegramConfig::webhook("123:BOTTOKEN", "127.0.0.1:0", "tg-hook-secret");
    cfg.api_root = root;
    cfg.allow_loopback_http = true;
    let sense =
        TelegramSense::start(cfg, "tok-tg", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bill.pdf");
    std::fs::write(&path, b"%PDF-1.7").unwrap();
    let send = |id: u64, chat: &str, file: bool| {
        let file = file.then(|| ouro_sense_sdk::AttachmentRef {
            handle: "h".into(),
            mime: "application/pdf".into(),
            bytes: 8,
            name: Some("bill.pdf".into()),
            path: Some(path.to_string_lossy().into_owned()),
        });
        let out = OutboundParams {
            meta: host.meta(),
            idempotency_key: format!("beside-{id}"),
            transport: "telegram".into(),
            conversation_id: chat.into(),
            thread_id: None,
            in_reply_to: None,
            kind: OutboundKind::Message,
            stream_id: None,
            text: "hello".into(),
            composed_ui: None,
            attachments: file.into_iter().collect(),
            asked_by: None,
        };
        assert!(host.push(method::OUTBOUND, &out, Some(id)));
    };
    send(901, "1", true);
    send(902, "1", false);
    send(903, "2", false);
    is_going.recv_timeout(PATIENCE).unwrap();
    send(904, "2", true);
    for id in [903, 904] {
        let answer = host.next_response(id);
        assert!(matches!(answer, Some(Ok(_))), "{id}: {answer:?}");
    }
    let early = host.recv_response(902, Duration::from_millis(200));
    assert!(early.is_none(), "{early:?}");
    release.send(()).unwrap();
    for id in [901, 902] {
        let answer = host.next_response(id);
        assert!(matches!(answer, Some(Ok(_))), "{id}: {answer:?}");
    }
    sense.stop();
}

/// A stopped agent's bot may be answering from its next computer, and Telegram has one reader.
#[test]
fn it_asks_telegram_for_messages_only_while_its_agent_is_there() {
    let (addr, calls) = start_mock_tg().unwrap();
    let polls = || {
        let calls = calls.lock().unwrap();
        calls
            .iter()
            .filter(|(url, _)| url.ends_with("/getUpdates"))
            .count()
    };
    let dir = tempfile::tempdir().unwrap();
    let (_host, connector) = MockHost::new("tok-tg", Limits::default(), true);
    MockHost::refuse_next(&connector, u32::MAX);
    let mut cfg = TelegramConfig::long_poll("123:BOTTOKEN", dir.path().join("offset"));
    cfg.api_root = format!("http://{addr}");
    cfg.allow_loopback_http = true;
    let back = connector.share();
    let sense =
        TelegramSense::start(cfg, "tok-tg", Arc::new(connector), Arc::new(NullSink)).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(polls(), 0);

    MockHost::refuse_next(&back, 0);
    assert!(sense.client().wait_connected(PATIENCE));
    until("it asks Telegram for messages", || polls() > 0);
}
