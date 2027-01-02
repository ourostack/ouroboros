//! An inline iMessage reply names the message it answers, and files go out through BlueBubbles'
//! attachment upload, in one iMessage with their caption where that works.

use ouro_sense_sdk::{
    AttachmentRef, ContentBlock, HostMeta, InboundParams, NullSink, OutboundKind, OutboundParams,
    SenseHandler, code,
};
use sense_imessage::event::{ParsedEvent, parse_webhook_event};
use sense_imessage::{
    BlueBubblesApi, BlueBubblesConfig, IMessageHandler, OutboundConfig, ShutdownSignal,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CHAT: &str = "iMessage;-;+15550100";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nchart-pixels";

// ---- quoted replies -----------------------------------------------------------------------

fn parse(data: Value) -> Option<InboundParams> {
    let body = json!({"type": "new-message", "data": data});
    match parse_webhook_event(&body, 1_000).unwrap() {
        ParsedEvent::Inbound { params, .. } => Some(*params),
        ParsedEvent::Ignored(_) => None,
    }
}

/// An ordinary incoming message (`msg-2`), with `extra` fields merged in.
fn message(extra: Value) -> Value {
    let mut m = json!({
        "guid": "msg-2",
        "isFromMe": false,
        "chatGuid": CHAT,
        "handle": {"address": "+15550100"},
        "text": "sounds good",
    });
    m.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    m
}

#[test]
fn a_partial_group_keeps_the_original_count_for_messages_and_reactions() {
    for reaction in [false, true] {
        for (other, complete) in [
            (json!({"address":"second@example.test"}), true),
            (json!({}), false),
            (json!({"address":"   "}), false),
            (json!({"address":42}), false),
        ] {
            let mut data = message(json!({
                "chatGuid":"iMessage;+;room",
                "handle":{"address":"first@example.test"},
                "chats":[{"guid":"iMessage;+;room","participants":[{"address":"first@example.test"}, other]}]
            }));
            if reaction {
                data["associatedMessageType"] = json!(2000);
                data["associatedMessageGuid"] = json!("p:0/previous");
            }
            let meta = parse(data).unwrap().transport_meta;
            assert_eq!(meta["is_group"], true);
            assert_eq!(meta["participant_count"], 2);
            assert_eq!(
                meta["participants"].as_array().unwrap().len(),
                if complete { 2 } else { 1 }
            );
        }
    }
}

#[test]
fn a_roster_from_another_chat_cannot_authorize_messages_or_reactions() {
    for reaction in [false, true] {
        for guid in [json!("iMessage;+;other"), Value::Null, json!(" ")] {
            let mut data = message(json!({
                "chatGuid":"iMessage;+;room",
                "handle":{"address":"first@example.test"},
                "chats":[{"guid":guid, "participants":[{"address":"first@example.test"}]}]
            }));
            if reaction {
                data["associatedMessageType"] = json!(2000);
                data["associatedMessageGuid"] = json!("p:0/previous");
            }
            let p = parse(data).unwrap();
            assert_eq!(p.conversation_id, "iMessage;+;room");
            assert_eq!(p.transport_meta["is_group"], true);
            assert_eq!(
                p.transport_meta["participants"],
                json!(["first@example.test"])
            );
            assert!(p.transport_meta["participant_count"].is_null());
        }
    }
}

#[test]
fn an_inline_reply_names_the_message_it_answers() {
    let p = parse(message(json!({"threadOriginatorGuid": "msg-1"}))).unwrap();
    assert_eq!(p.thread_id.as_deref(), Some("msg-1"));
    assert_eq!(p.transport_meta["reply_to"], json!({"message_id": "msg-1"}));
    assert_eq!(p.transport_meta["message_id"], "msg-2");
}

#[test]
fn only_the_thread_originator_marks_a_reply() {
    // `replyToGuid` is not read: its meaning differs between BlueBubbles setups.
    let p = parse(message(json!({"replyToGuid": "msg-1"}))).unwrap();
    assert_eq!(p.thread_id, None);
    assert!(p.transport_meta.get("reply_to").is_none());

    // A message that names itself as its own thread is not a reply.
    let p = parse(message(json!({"threadOriginatorGuid": "msg-2"}))).unwrap();
    assert_eq!(p.thread_id, None);
    assert!(p.transport_meta.get("reply_to").is_none());

    let p = parse(message(json!({"threadOriginatorGuid": "  "}))).unwrap();
    assert!(p.transport_meta.get("reply_to").is_none());
}

#[test]
fn a_sticker_on_a_message_names_that_message() {
    let p = parse(message(json!({
        "associatedMessageType": 1000,
        "associatedMessageGuid": "p:0/msg-1",
    })))
    .unwrap();
    assert_eq!(p.thread_id, None);
    assert_eq!(p.transport_meta["reply_to"], json!({"message_id": "msg-1"}));

    let p = parse(message(json!({
        "associatedMessageType": 1000,
        "associatedMessageGuid": "bp:msg-1",
    })))
    .unwrap();
    assert_eq!(p.transport_meta["reply_to"]["message_id"], "msg-1");
}

#[test]
fn a_tapback_is_a_reaction_not_a_reply() {
    let p = parse(message(json!({
        "associatedMessageType": 2000,
        "associatedMessageGuid": "p:0/msg-1",
    })))
    .unwrap();
    assert_eq!(
        p.content_blocks,
        vec![ContentBlock::Reaction {
            target_external_id: "msg-1".into(),
            name: "heart".into(),
        }]
    );
    assert!(p.transport_meta.get("reply_to").is_none());
}

// ---- files going out ----------------------------------------------------------------------

type Calls = Arc<Mutex<Vec<(String, String)>>>;

/// A BlueBubbles stand-in: records each call's path and body, and answers attachment uploads
/// with the HTTP statuses queued in `uploads` (200 once the queue is empty).
struct BlueBubbles {
    addr: std::net::SocketAddr,
    calls: Calls,
    uploads: Arc<Mutex<VecDeque<u16>>>,
    together: Arc<AtomicU16>,
    /// What it answers to a file it should keep for a combined message.
    keep: Arc<AtomicU16>,
    version: Arc<Mutex<&'static str>>,
    /// Whether Messages fails the combined message after BlueBubbles took it.
    fails_later: Arc<AtomicBool>,
    /// While set, a file isn't answered, and nothing sent after it is taken.
    frozen: Arc<AtomicBool>,
    /// Whether its Messages helper is gone, so it refuses a combined message before sending it.
    helper_down: Arc<AtomicBool>,
    /// How long it takes, the first time, to find the message a reply is for.
    target_takes: Arc<Mutex<Duration>>,
}

impl BlueBubbles {
    /// One without the route for files and text in one message, so they go out apart.
    fn without_together() -> BlueBubbles {
        let bb = BlueBubbles::start();
        bb.together.store(404, Ordering::SeqCst);
        bb
    }

    fn start() -> BlueBubbles {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let calls: Calls = Arc::default();
        let uploads: Arc<Mutex<VecDeque<u16>>> = Arc::default();
        let (seen, script) = (Arc::clone(&calls), Arc::clone(&uploads));
        let together = Arc::new(AtomicU16::new(200));
        let keep = Arc::new(AtomicU16::new(200));
        let version = Arc::new(Mutex::new("1.9.9"));
        let fails_later = Arc::new(AtomicBool::new(false));
        let (one_message, kept) = (Arc::clone(&together), Arc::clone(&keep));
        let (runs, fails) = (Arc::clone(&version), Arc::clone(&fails_later));
        let frozen = Arc::new(AtomicBool::new(false));
        let stuck = Arc::clone(&frozen);
        let helper_down = Arc::new(AtomicBool::new(false));
        let target_takes = Arc::new(Mutex::new(Duration::ZERO));
        let (no_helper, slow) = (Arc::clone(&helper_down), Arc::clone(&target_takes));
        std::thread::spawn(move || {
            let (mut files, mut texts) = (0, 0);
            for mut req in server.incoming_requests() {
                let path = req.url().split('?').next().unwrap_or("").to_string();
                let mut body = Vec::new();
                let _ = req.as_reader().read_to_end(&mut body);
                let body = String::from_utf8_lossy(&body).into_owned();
                let temp = body
                    .split_once("name=\"tempGuid\"\r\n\r\n")
                    .and_then(|(_, rest)| rest.lines().next())
                    .map(str::to_owned);
                let answer = match path.as_str() {
                    "/api/v1/server/info" => {
                        Some((200, json!({"server_version": *runs.lock().unwrap()})))
                    }
                    "/api/v1/attachment/upload" => {
                        let status = kept.load(Ordering::SeqCst);
                        Some((status, json!({"path": "kept/file.png"})))
                    }
                    "/api/v1/message/bb-both-1" if fails.load(Ordering::SeqCst) => {
                        Some((200, json!({"guid": "bb-both-1", "error": 22})))
                    }
                    _ => None,
                };
                if path != "/api/v1/server/info" {
                    seen.lock().unwrap().push((path.clone(), body));
                }
                let file = ["/api/v1/message/multipart", "/api/v1/message/attachment"];
                while file.contains(&path.as_str()) && stuck.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let whole = match path.as_str() {
                    "/api/v1/message/multipart" if no_helper.load(Ordering::SeqCst) => Some((
                        500,
                        json!({"status": 500, "message": "Message Send Error", "error": {
                            "type": "iMessage Error",
                            "message": "iMessage Private API Helper is not connected!"
                        }}),
                    )),
                    "/api/v1/message/query" => {
                        let takes = std::mem::take(&mut *slow.lock().unwrap());
                        std::thread::sleep(takes);
                        let asked: Value =
                            serde_json::from_str(&seen.lock().unwrap().last().unwrap().1).unwrap();
                        Some((
                            200,
                            json!({"status": 200, "metadata": {
                                "offset": 0, "count": 1, "total": 1, "limit": asked["limit"]
                            }, "data": [
                                {"guid": "asked-1", "originalROWID": 1, "chats": [{"guid": CHAT}]}
                            ]}),
                        ))
                    }
                    _ => None,
                };
                if let Some((status, reply)) = whole {
                    let _ = req.respond(
                        tiny_http::Response::from_string(reply.to_string())
                            .with_status_code(tiny_http::StatusCode(status)),
                    );
                    continue;
                }
                if let Some((status, data)) = answer {
                    let reply = json!({"status": status, "data": data}).to_string();
                    let _ = req.respond(
                        tiny_http::Response::from_string(reply)
                            .with_status_code(tiny_http::StatusCode(status)),
                    );
                    continue;
                }
                let (status, guid) = match path.as_str() {
                    "/api/v1/message/multipart" => {
                        (one_message.load(Ordering::SeqCst), "bb-both-1".into())
                    }
                    "/api/v1/message/attachment" => {
                        let status = script.lock().unwrap().pop_front().unwrap_or(200);
                        files += 1;
                        (status, format!("bb-file-{files}"))
                    }
                    "/api/v1/message/text" => {
                        texts += 1;
                        (200, format!("bb-text-{texts}"))
                    }
                    _ => (200, String::new()),
                };
                let mut data = json!({
                    "guid": guid, "error": if status >= 500 { 33 } else { 0 },
                    "chatGuid": CHAT, "tempGuid": if status == 502 { None } else { temp },
                    "isFromMe": true,
                    "dateDelivered": if status == 503 { Some(1) } else { None }
                });
                if status != 200 {
                    data["isSent"] = json!(false);
                }
                let reply = json!({"status": status, "message": "scripted", "data": data});
                let _ = req.respond(
                    tiny_http::Response::from_string(reply.to_string())
                        .with_status_code(tiny_http::StatusCode(status)),
                );
            }
        });
        BlueBubbles {
            addr,
            calls,
            uploads,
            together,
            keep,
            version,
            fails_later,
            frozen,
            helper_down,
            target_takes,
        }
    }

    fn handler(&self) -> IMessageHandler {
        self.handler_with(no_lookup())
    }

    fn handler_with(&self, cfg: OutboundConfig) -> IMessageHandler {
        let api = BlueBubblesApi::new(BlueBubblesConfig {
            base_url: format!("http://{}", self.addr),
            password: "pass".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        })
        .unwrap();
        IMessageHandler::new(
            Arc::new(api),
            cfg,
            Arc::new(NullSink),
            Arc::new(ShutdownSignal::default()),
        )
    }

    /// `(path, body)` of each call, in order, without typing calls.
    fn calls(&self) -> Vec<(String, String)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| !path.contains("typing"))
            .cloned()
            .collect()
    }

    fn uploads_of(&self, name: &str) -> usize {
        self.calls()
            .iter()
            .filter(|(path, body)| {
                path == "/api/v1/message/attachment"
                    && body.contains(&format!("filename=\"{name}\""))
            })
            .count()
    }
}

fn message_with(key: &str, text: &str, files: &[(&str, &Path)]) -> OutboundParams {
    OutboundParams {
        asked_by: None,
        in_reply_to: None,
        meta: HostMeta {
            nonce: "n".into(),
            seq: 1,
        },
        idempotency_key: key.into(),
        transport: "imessage".into(),
        conversation_id: CHAT.into(),
        thread_id: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: text.into(),
        composed_ui: None,
        attachments: files
            .iter()
            .map(|(name, path)| AttachmentRef {
                handle: format!("attachment:outbound:{name}"),
                mime: "image/png".into(),
                bytes: PNG.len() as u64,
                name: Some((*name).into()),
                path: Some(path.to_string_lossy().into_owned()),
            })
            .collect(),
    }
}

#[test]
fn the_sense_says_it_can_send_files() {
    assert!(sense_imessage::capabilities().media_upload);
}

#[test]
fn a_photo_goes_out_alone_with_no_text_call() {
    let bb = BlueBubbles::start();
    let dir = tempfile::tempdir().unwrap();
    let photo = dir.path().join("staged.png");
    std::fs::write(&photo, PNG).unwrap();

    let receipt = bb
        .handler()
        .outbound(message_with("k-photo", "", &[("chart.png", &photo)]))
        .unwrap();
    assert_eq!(receipt.external_message_id, "bb-file-1");
    let calls = bb.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let (path, body) = &calls[0];
    assert_eq!(path, "/api/v1/message/attachment");
    assert!(body.contains("filename=\"chart.png\""));
    assert!(body.contains("Content-Type: image/png"));
    assert!(body.contains("chart-pixels"));
    assert!(body.contains("ouro:att:k-photo:0"));
}

/// Sent after its photo, a caption waits while Messages works on the photo (#4706).
#[test]
fn a_caption_goes_out_in_one_message_with_its_photos() {
    let bb = BlueBubbles::start();
    let dir = tempfile::tempdir().unwrap();
    let photo = dir.path().join("staged.png");
    std::fs::write(&photo, PNG).unwrap();
    let message = message_with(
        "k-cap",
        "Your packages came",
        &[("box.png", &photo), ("bag.png", &photo)],
    );

    let handler = bb.handler();
    let receipt = handler.outbound(message.clone()).unwrap();
    assert_eq!(receipt.external_message_id, "bb-both-1");
    assert!(receipt.other_message_ids.is_empty());
    let calls = bb.calls();
    let paths: Vec<_> = calls.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(
        paths[..3],
        [
            "/api/v1/attachment/upload",
            "/api/v1/attachment/upload",
            "/api/v1/message/multipart"
        ]
    );
    assert!(!paths.iter().any(|p| p.ends_with("/text")), "{paths:?}");
    let sent: Value = serde_json::from_str(&calls[2].1).unwrap();
    assert_eq!(
        sent["parts"],
        json!([
            {"partIndex": 0, "attachment": "kept/file.png", "name": "box.png"},
            {"partIndex": 1, "attachment": "kept/file.png", "name": "bag.png"},
            {"partIndex": 2, "text": "Your packages came"},
        ])
    );
    // Asking again gives the saved receipt and posts nothing.
    let again = handler.outbound(message).unwrap();
    assert_eq!(again.external_message_id, "bb-both-1");
    assert_eq!(bb.calls().len(), calls.len());
}

/// Messages can freeze before the file has left, and then its caption waits too (#4706).
#[test]
fn words_sent_before_a_file_leave_though_the_file_is_stuck() {
    let bb = BlueBubbles::start();
    bb.frozen.store(true, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let photo = dir.path().join("staged.png");
    std::fs::write(&photo, PNG).unwrap();
    let handler = bb.handler();
    let words = message_with("k-words", "The door code is 4410", &[]);
    let receipt = handler.outbound(words).unwrap();
    assert_eq!(receipt.external_message_id, "bb-text-1");

    let file = message_with("k-file", "The map", &[("map.png", &photo)]);
    std::thread::scope(|s| {
        let sending = s.spawn(|| handler.outbound(file));
        while !bb.calls().iter().any(|(p, _)| p.ends_with("/multipart")) {
            assert!(!sending.is_finished(), "the file never reached Messages");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(!sending.is_finished(), "the file and its caption wait");
        bb.frozen.store(false, Ordering::SeqCst);
        let receipt = sending.join().unwrap().unwrap();
        assert_eq!(receipt.external_message_id, "bb-both-1");
    });
}

#[test]
fn a_caption_follows_its_photo_when_they_cannot_go_as_one() {
    let dir = tempfile::tempdir().unwrap();
    let photo = dir.path().join("staged.png");
    std::fs::write(&photo, PNG).unwrap();
    let old = BlueBubbles::start();
    *old.version.lock().unwrap() = "1.9.7";
    let full = BlueBubbles::start();
    full.keep.store(500, Ordering::SeqCst);
    // BlueBubbles drops bold from a combined message, and before 1.9.8 fails on its text.
    for (bb, text) in [
        (old, "Your package came"),
        (full, "Your package came"),
        (BlueBubbles::start(), "Your **package** came"),
        (BlueBubbles::without_together(), "Your package came"),
    ] {
        let receipt = bb
            .handler()
            .outbound(message_with("k-cap", text, &[("box.png", &photo)]))
            .unwrap();
        assert_eq!(receipt.external_message_id, "bb-text-1");
        assert_eq!(receipt.other_message_ids, ["bb-file-1"]);
        let calls = bb.calls();
        let sent: Vec<_> = calls
            .iter()
            .map(|(path, _)| path.as_str())
            .filter(|p| ["/api/v1/message/attachment", "/api/v1/message/text"].contains(p))
            .collect();
        assert_eq!(sent, ["/api/v1/message/attachment", "/api/v1/message/text"]);
    }
}

/// Starting over apart would send the text that already went a second time.
#[test]
fn a_failed_combined_message_is_not_split_once_later_text_went() {
    let dir = tempfile::tempdir().unwrap();
    let photo = dir.path().join("staged.png");
    std::fs::write(&photo, PNG).unwrap();
    let bb = BlueBubbles::start();
    bb.fails_later.store(true, Ordering::SeqCst);
    let handler = bb.handler_with(OutboundConfig::default());
    let long = "The parcel came to the side door. ".repeat(80);
    let message = message_with("k-long", &long, &[("box.png", &photo)]);
    let first = handler.outbound(message.clone()).unwrap_err();
    assert!(first.message.contains("text 2"), "{}", first.message);
    let texts = |bb: &BlueBubbles| {
        let calls = bb.calls();
        let text = |c: &&(String, String)| c.0.ends_with("/message/text");
        calls.iter().filter(text).count()
    };
    assert_eq!(texts(&bb), 1);

    bb.keep.store(500, Ordering::SeqCst);
    let again = handler.outbound(message).unwrap_err();
    assert!(
        again.message.contains("Accepted: text 2"),
        "{}",
        again.message
    );
    assert_eq!((texts(&bb), bb.uploads_of("box.png")), (1, 0));
}

#[test]
fn a_combined_message_that_may_have_gone_is_never_sent_again_apart() {
    let dir = tempfile::tempdir().unwrap();
    let photo = dir.path().join("staged.png");
    std::fs::write(&photo, PNG).unwrap();
    // A 400 can mean an earlier try is still going out.
    for status in [400, 502] {
        let bb = BlueBubbles::start();
        bb.together.store(status, Ordering::SeqCst);
        let handler = bb.handler();
        let message = message_with("k-cap", "Your package came", &[("box.png", &photo)]);
        let first = handler.outbound(message.clone()).unwrap_err();
        if status == 502 {
            assert_eq!(first.code, code::UNCONFIRMED, "{first:?}");
        }
        assert_eq!(
            handler.recover_outbound(message).unwrap_err().code,
            code::UNCONFIRMED
        );
        let calls = bb.calls();
        let tries = |end: &str| calls.iter().filter(|(p, _)| p.ends_with(end)).count();
        assert_eq!(tries("/message/multipart"), 1);
        assert_eq!(tries("/message/attachment") + tries("/message/text"), 0);
    }
}

#[test]
fn a_combined_message_refused_without_the_messages_helper_goes_once_it_is_back() {
    let dir = tempfile::tempdir().unwrap();
    let photo = dir.path().join("staged.png");
    std::fs::write(&photo, PNG).unwrap();
    let bb = BlueBubbles::start();
    bb.helper_down.store(true, Ordering::SeqCst);
    let handler = bb.handler();
    let message = message_with("k-cap", "Your package came", &[("box.png", &photo)]);
    let refused = handler.outbound(message.clone()).unwrap_err();
    assert_eq!(refused.data, Some(json!({"nothing_sent": true})));

    bb.helper_down.store(false, Ordering::SeqCst);
    let receipt = handler.outbound(message).unwrap();
    assert_eq!(receipt.external_message_id, "bb-both-1");
}

/// Asking whether they can go as one would leave too little of the send's time to post.
#[test]
fn a_photo_and_caption_go_apart_when_finding_the_message_they_answer_took_long() {
    let dir = tempfile::tempdir().unwrap();
    let photo = dir.path().join("staged.png");
    std::fs::write(&photo, PNG).unwrap();
    for (takes, primary) in [(0, "bb-both-1"), (1_800, "bb-text-1")] {
        let bb = BlueBubbles::start();
        *bb.target_takes.lock().unwrap() = Duration::from_millis(takes);
        let mut message = message_with("k-cap", "Your package came", &[("box.png", &photo)]);
        message.in_reply_to = Some("asked-1".into());
        let receipt = bb.handler().outbound(message).unwrap();
        assert_eq!(receipt.external_message_id, primary);
    }
}

#[test]
fn a_file_that_cannot_be_read_stops_the_send_before_anything_goes_out() {
    let bb = BlueBubbles::start();
    let dir = tempfile::tempdir().unwrap();
    let photo = dir.path().join("staged.png");
    std::fs::write(&photo, PNG).unwrap();
    let gone = dir.path().join("gone.png");
    let handler = bb.handler();
    #[allow(unused_mut)]
    let mut cases = vec![
        ("k-gone", gone.clone()),
        ("k-dir", dir.path().to_path_buf()),
    ];
    // A link where the staged copy was is refused even when what it leads to can be read.
    #[cfg(unix)]
    {
        let link = dir.path().join("link.png");
        std::os::unix::fs::symlink(&photo, &link).unwrap();
        cases.push(("k-link", link));
    }

    for (key, missing) in &cases {
        let err = handler
            .outbound(message_with(
                key,
                "two photos",
                &[("a.png", &photo), ("b.png", missing)],
            ))
            .unwrap_err();
        assert_eq!(err.code, code::TERMINAL);
        assert_eq!(
            err.message,
            "attachment `b.png` can't be read where it was staged; nothing was sent"
        );
    }
    assert!(bb.calls().is_empty(), "{:?}", bb.calls());
}

#[test]
fn a_file_refused_at_the_end_of_a_stream_does_not_hide_the_words_that_went() {
    let bb = BlueBubbles::start();
    let dir = tempfile::tempdir().unwrap();
    let photo = dir.path().join("staged.png");
    std::fs::write(&photo, PNG).unwrap();
    let gone = dir.path().join("gone.png");
    let handler = bb.handler();
    let stream = |kind, key: &str, files: &[(&str, &Path)]| {
        let mut p = message_with(key, "Here it is", files);
        p.kind = kind;
        p.stream_id = Some("s".into());
        handler.outbound(p)
    };
    stream(OutboundKind::StreamStart, "k-open", &[]).unwrap();
    bb.uploads.lock().unwrap().push_back(500);
    for (key, file) in [("k-gone", &gone), ("k-refused", &photo)] {
        let err = stream(OutboundKind::StreamFinal, key, &[("a.png", file)]).unwrap_err();
        assert_eq!(err.data, Some(json!({"partial": true})), "{err:?}");
        assert!(!err.message.contains("nothing was sent"), "{err:?}");
        assert!(err.message.contains("already sent"), "{err:?}");
    }
}

#[test]
fn an_upload_error_without_a_matching_rejection_does_not_release_another_post() {
    for status in [502, 503] {
        let bb = BlueBubbles::without_together();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("map.png");
        std::fs::write(&file, PNG).unwrap();
        let handler = bb.handler();
        let message = message_with("k-doubt", "Map", &[("map.png", &file)]);
        bb.uploads.lock().unwrap().push_back(status);
        assert!(handler.outbound(message.clone()).is_err());
        assert_eq!(
            handler.recover_outbound(message).unwrap_err().code,
            code::UNCONFIRMED
        );
        assert_eq!(bb.uploads_of("map.png"), 1);
        assert!(!bb.calls().iter().any(|(path, _)| path.ends_with("/text")));
    }
}

#[test]
fn a_retry_after_a_failed_upload_sends_only_what_did_not_go_out() {
    let bb = BlueBubbles::without_together();
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.png"), dir.path().join("b.png"));
    std::fs::write(&a, PNG).unwrap();
    std::fs::write(&b, PNG).unwrap();
    let handler = bb.handler();
    let message = message_with("k-retry", "both", &[("a.png", &a), ("b.png", &b)]);

    bb.uploads.lock().unwrap().extend([200, 500]);
    let mixed = handler.outbound(message.clone()).unwrap_err();
    assert!(mixed.message.contains("Accepted: file 1. Not sent: file 2"));
    assert_eq!(mixed.data.unwrap()["partial"], true);
    assert_eq!((bb.uploads_of("a.png"), bb.uploads_of("b.png")), (1, 1));
    // A receipt check, unlike crash recovery, cannot retry the refused file or start the caption.
    let before = bb.calls().len();
    let partial = handler.outbound_receipt(message.clone()).unwrap_err();
    assert_eq!(partial.code, code::UNCONFIRMED);
    assert!(partial.message.contains("Accepted: file 1"));
    assert_eq!(bb.calls().len(), before);
    assert!(
        !bb.calls()
            .iter()
            .any(|(path, _)| path == "/api/v1/message/text")
    );

    let receipt = handler.outbound(message.clone()).unwrap();
    assert_eq!(receipt.external_message_id, "bb-text-1");
    assert_eq!((bb.uploads_of("a.png"), bb.uploads_of("b.png")), (1, 2));

    // Delivered: the same key answers from the receipt and sends nothing.
    let before = bb.calls().len();
    assert_eq!(
        handler.outbound(message).unwrap().external_message_id,
        "bb-text-1"
    );
    assert_eq!(bb.calls().len(), before);
}

/// A BlueBubbles stand-in that answers each request with `Connection: keep-alive`, then drops the
/// socket the moment anything else arrives on it: a keep-alive timeout landing just as the next
/// request starts. Returns its address and how many uploads it answered.
fn start_closing_bb() -> (std::net::SocketAddr, Arc<Mutex<usize>>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let uploads: Arc<Mutex<usize>> = Arc::default();
    let count = Arc::clone(&uploads);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { continue };
            let count = Arc::clone(&count);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0u8; len];
                if reader.read_exact(&mut body).is_err() {
                    return;
                }
                *count.lock().unwrap() += 1;
                let n = *count.lock().unwrap();
                let reply = json!({"status": 200, "data": {"guid": format!("bb-file-{n}")}});
                let reply = reply.to_string();
                let mut conn = conn;
                let _ = write!(
                    conn,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = conn.flush();
                // The next request on this socket is met with a close, unread.
                let mut peek = [0u8; 1];
                let _ = reader.get_mut().peek(&mut peek);
            });
        }
    });
    (addr, uploads)
}

#[test]
fn several_large_photos_go_out_even_when_bluebubbles_drops_idle_connections() {
    let (addr, uploads) = start_closing_bb();
    let dir = tempfile::tempdir().unwrap();
    let big = vec![0xA5u8; 320 * 1024];
    let paths: Vec<_> = (1..=4)
        .map(|i| {
            let p = dir.path().join(format!("shot-{i}.jpg"));
            std::fs::write(&p, &big).unwrap();
            p
        })
        .collect();
    let files: Vec<(String, &Path)> = paths
        .iter()
        .enumerate()
        .map(|(i, p)| (format!("shot-{}.jpg", i + 1), p.as_path()))
        .collect();
    let files: Vec<(&str, &Path)> = files.iter().map(|(n, p)| (n.as_str(), *p)).collect();
    let handler = IMessageHandler::new(
        Arc::new(
            BlueBubblesApi::new(BlueBubblesConfig {
                base_url: format!("http://{addr}"),
                password: "pass".into(),
                allow_loopback_http: true,
                timeout: Duration::from_secs(5),
            })
            .unwrap(),
        ),
        no_lookup(),
        Arc::new(NullSink),
        Arc::new(ShutdownSignal::default()),
    );

    let receipt = handler
        .outbound(message_with("k-four", "", &files))
        .unwrap();
    assert_eq!(receipt.external_message_id, "bb-file-1");
    assert_eq!(*uploads.lock().unwrap(), 4);
}

#[test]
fn a_failed_upload_names_the_file_and_why() {
    // Nothing listens here once the listener is dropped, so the upload is refused by the OS.
    let addr = crate::catch_up::listen_on_own_port().local_addr().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let photo = dir.path().join("staged.png");
    std::fs::write(&photo, PNG).unwrap();
    let handler = IMessageHandler::new(
        Arc::new(
            BlueBubblesApi::new(BlueBubblesConfig {
                base_url: format!("http://{addr}"),
                password: "bb-secret-77".into(),
                allow_loopback_http: true,
                timeout: Duration::from_secs(5),
            })
            .unwrap(),
        ),
        no_lookup(),
        Arc::new(NullSink),
        Arc::new(ShutdownSignal::default()),
    );

    let err = handler
        .outbound(message_with(
            "k-refused",
            "",
            &[("a.png", &photo), ("b.png", &photo)],
        ))
        .unwrap_err();
    assert_eq!(err.code, code::RETRYABLE);
    assert!(
        err.message.starts_with(
            "attachment `a.png` (1 of 2) not sent: BlueBubbles connection failed on api/v1/message/attachment: "
        ),
        "{}",
        err.message
    );
    assert!(
        err.message.to_lowercase().contains("refused"),
        "{}",
        err.message
    );
    assert!(!err.message.contains("bb-secret-77"), "{}", err.message);
}

/// A send that doesn't then ask what became of the text, for a stand-in server that counts calls.
fn no_lookup() -> OutboundConfig {
    OutboundConfig {
        verdict_wait: Duration::ZERO,
        ..OutboundConfig::default()
    }
}
