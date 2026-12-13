#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! An inline iMessage reply names the message it answers, and files go out through BlueBubbles'
//! attachment upload before any caption.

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
fn an_inline_reply_names_the_message_it_answers() {
    let p = parse(message(json!({"threadOriginatorGuid": "msg-1"}))).unwrap();
    assert_eq!(p.thread_id.as_deref(), Some("msg-1"));
    assert_eq!(p.transport_meta["reply_to"], json!({"message_id": "msg-1"}));
    assert_eq!(p.transport_meta["message_guid"], "msg-2");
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
}

impl BlueBubbles {
    fn start() -> BlueBubbles {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let calls: Calls = Arc::default();
        let uploads: Arc<Mutex<VecDeque<u16>>> = Arc::default();
        let (seen, script) = (Arc::clone(&calls), Arc::clone(&uploads));
        std::thread::spawn(move || {
            let (mut files, mut texts) = (0, 0);
            for mut req in server.incoming_requests() {
                let path = req.url().split('?').next().unwrap_or("").to_string();
                let mut body = Vec::new();
                let _ = req.as_reader().read_to_end(&mut body);
                let body = String::from_utf8_lossy(&body).into_owned();
                seen.lock().unwrap().push((path.clone(), body));
                let (status, guid) = match path.as_str() {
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
                let reply =
                    json!({"status": status, "message": "scripted", "data": {"guid": guid}});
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
        }
    }

    fn handler(&self) -> IMessageHandler {
        let api = BlueBubblesApi::new(BlueBubblesConfig {
            base_url: format!("http://{}", self.addr),
            password: "pass".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        })
        .unwrap();
        IMessageHandler::new(
            Arc::new(api),
            OutboundConfig::default(),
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

#[test]
fn a_caption_follows_its_photo() {
    let bb = BlueBubbles::start();
    let dir = tempfile::tempdir().unwrap();
    let photo = dir.path().join("staged.png");
    std::fs::write(&photo, PNG).unwrap();

    let receipt = bb
        .handler()
        .outbound(message_with(
            "k-cap",
            "Your package came",
            &[("box.png", &photo)],
        ))
        .unwrap();
    assert_eq!(receipt.external_message_id, "bb-text-1");
    let paths: Vec<String> = bb.calls().into_iter().map(|(path, _)| path).collect();
    assert_eq!(
        paths,
        vec!["/api/v1/message/attachment", "/api/v1/message/text"]
    );
    assert!(bb.calls()[1].1.contains("Your package came"));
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
fn a_retry_after_a_failed_upload_sends_only_what_did_not_go_out() {
    let bb = BlueBubbles::start();
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.png"), dir.path().join("b.png"));
    std::fs::write(&a, PNG).unwrap();
    std::fs::write(&b, PNG).unwrap();
    let handler = bb.handler();
    let message = message_with("k-retry", "both", &[("a.png", &a), ("b.png", &b)]);

    bb.uploads.lock().unwrap().extend([200, 500]);
    assert!(handler.outbound(message.clone()).is_err());
    assert_eq!((bb.uploads_of("a.png"), bb.uploads_of("b.png")), (1, 1));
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
