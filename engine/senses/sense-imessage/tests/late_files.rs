//! A file BlueBubbles doesn't have yet when its message comes. On 2026-12-23 it answered a photo
//! with HTTP 500, "Attachment does not exist in disk!", and had it within about a minute.

use crate::catch_up::{Host, Rig, row, sense};
use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::{Frame, InboundParams, Limits, NullSink, method, now_ms};
use sense_imessage::{IMessageConfig, IMessageSense};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nimg";
const MINUTE_MS: u64 = 60_000;

/// A stand-in BlueBubbles that refuses the first `refusals` asks for a file, then serves it.
fn bluebubbles(refusals: usize) -> (SocketAddr, Arc<AtomicUsize>) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let asks = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asks);
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let _ = if !req.url().starts_with("/api/v1/attachment/") {
                req.respond(tiny_http::Response::from_string(r#"{"status":200}"#))
            } else if count.fetch_add(1, Ordering::SeqCst) < refusals {
                let body = json!({"status": 500, "error": {
                    "type": "Server Error", "message": "Attachment does not exist in disk!"
                }});
                req.respond(
                    tiny_http::Response::from_string(body.to_string()).with_status_code(500),
                )
            } else {
                req.respond(tiny_http::Response::from_data(PNG))
            };
        }
    });
    (addr, asks)
}

fn photo(text: &str) -> Value {
    let mut message = row(7, 0, text);
    message["attachments"] =
        json!([{"guid": "att-1", "mimeType": "image/png", "transferName": "a.png"}]);
    message
}

fn words(p: &InboundParams) -> String {
    let blocks = serde_json::to_value(&p.content_blocks).unwrap();
    blocks[0]["text"].as_str().unwrap().to_string()
}

fn wanted(dir: &std::path::Path) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join("late-files.json")).unwrap()).unwrap()
}

#[test]
fn a_photo_refused_twice_follows_its_words() {
    let (bb, asks) = bluebubbles(2);
    let (host, connector) = MockHost::new("tok-late", Limits::default(), true);
    let staging = tempfile::tempdir().unwrap();
    let cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb}"),
        "bb-pass",
        "hook-secret",
        staging.path().to_path_buf(),
    );
    let sense =
        IMessageSense::start(cfg, "tok-late", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(Duration::from_secs(10)));
    let listen = sense.local_addr().unwrap();
    let body = json!({"type": "new-message", "data": photo("look at this")});
    let reply = ureq::post(&format!("http://{listen}/webhook"))
        .set("X-BlueBubbles-Secret", "hook-secret")
        .send_string(&body.to_string())
        .unwrap();
    assert_eq!(reply.into_string().unwrap(), "ok");
    let next = || {
        let frame = host.recv_method(method::INBOUND, Duration::from_secs(30));
        let Some(Frame::Request { params, .. }) = frame else {
            panic!("expected an inbound message");
        };
        serde_json::from_value::<InboundParams>(params).unwrap()
    };

    let first = next();
    assert_eq!(words(&first), "look at this");
    assert!(first.attachments.is_empty());
    let missing = &first.transport_meta["attachment_errors"][0];
    assert_eq!(missing["name"], "a.png");
    assert_eq!(missing["follows"], true);

    let second = next();
    assert_eq!(second.conversation_id, first.conversation_id);
    assert_eq!(second.sender_external_id, first.sender_external_id);
    assert!(second.transport_meta["attachment_errors"].is_null());
    let file = &second.attachments[0];
    assert_eq!(file.mime, "image/png");
    assert_eq!(std::fs::read(file.path.as_ref().unwrap()).unwrap(), PNG);
    assert_eq!(asks.load(Ordering::SeqCst), 3);
    sense.stop();
}

#[test]
fn a_late_photo_survives_a_restart_and_comes_once() {
    let (bb, asks) = bluebubbles(1);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    let before = sense(bb, &host, dir.path());
    assert_eq!(before.post(&photo("")), 200);
    drop(before);

    let after = sense(bb, &host, dir.path());
    let now = now_ms();
    host.down.store(true, Ordering::SeqCst);
    assert!(after.webhook.fetch_late(now + MINUTE_MS));
    assert_eq!(host.texts().len(), 1);
    host.down.store(false, Ordering::SeqCst);
    // Not due again yet.
    assert!(!after.webhook.fetch_late(now + MINUTE_MS + 1));
    assert_eq!(asks.load(Ordering::SeqCst), 2);
    assert!(after.webhook.fetch_late(now + 2 * MINUTE_MS + 1));
    assert!(!after.webhook.fetch_late(now + 60 * MINUTE_MS));
    let got = host.got.lock().unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(got[1].attachments.len(), 1);
    assert_eq!(wanted(dir.path()), json!([]));
}

#[test]
fn a_photo_waits_for_its_message_and_comes_with_it_once() {
    let (bb, asks) = bluebubbles(1);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    let rig = sense(bb, &host, dir.path());
    // The host is away, so the message will be brought again.
    host.down.store(true, Ordering::SeqCst);
    assert_eq!(rig.post(&photo("look")), 503);
    host.down.store(false, Ordering::SeqCst);
    let now = now_ms();
    assert!(!rig.webhook.fetch_late(now + MINUTE_MS));
    assert_eq!(asks.load(Ordering::SeqCst), 1);

    // By then its photo is here, and goes with it.
    assert_eq!(rig.post(&photo("look")), 200);
    assert!(!rig.webhook.fetch_late(now + 60 * MINUTE_MS));
    assert_eq!(host.texts(), ["look"]);
    assert_eq!(host.got.lock().unwrap()[0].attachments.len(), 1);
    assert_eq!(wanted(dir.path()), json!([]));
}

#[test]
fn only_a_photo_that_never_comes_is_reported_missing() {
    let (bb, _) = bluebubbles(usize::MAX);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    let rig: Rig = sense(bb, &host, dir.path());
    assert_eq!(rig.post(&photo("")), 200);
    assert_eq!(host.texts(), ["[a file that is still on its way]"]);
    let now = now_ms();
    for minute in 1..=15 {
        assert!(rig.webhook.fetch_late(now + minute * MINUTE_MS));
        assert_eq!(host.texts().len(), 1, "told after {minute} minutes");
    }
    for minute in 16..=20 {
        rig.webhook.fetch_late(now + minute * MINUTE_MS);
    }
    assert_eq!(host.texts().len(), 2);
    let told = host.got.lock().unwrap()[1].clone();
    assert!(words(&told).contains("never came"));
    let error = &told.transport_meta["attachment_errors"][0];
    assert_eq!(error["follows"], false);
    assert!(
        (error["reason"].as_str().unwrap()).contains("does not exist in disk"),
        "{error}"
    );

    // The message read again after a restart, its file still gone, starts nothing.
    let again = sense(bb, &host, dir.path());
    assert_eq!(again.post(&photo("")), 200);
    assert_eq!(wanted(dir.path()), json!([]));
}

#[test]
fn a_photo_is_not_given_up_while_this_mac_or_bluebubbles_was_off() {
    let (bb, _) = bluebubbles(2);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(sense(bb, &host, dir.path()).post(&photo("look")), 200);

    // Back a day later, before BlueBubbles is.
    let day = now_ms() + 24 * 60 * MINUTE_MS;
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let early = sense(closed, &host, dir.path());
    for minute in 0..20 {
        assert!(early.webhook.fetch_late(day + minute * MINUTE_MS));
    }
    let after = sense(bb, &host, dir.path());
    assert!(after.webhook.fetch_late(day + 20 * MINUTE_MS));
    assert_eq!(host.texts(), ["look"]);
    assert!(after.webhook.fetch_late(day + 21 * MINUTE_MS));
    assert_eq!(host.got.lock().unwrap()[1].attachments.len(), 1);
}

#[test]
fn an_unreadable_list_of_late_files_is_reported_and_started_over() {
    let (bb, _) = bluebubbles(1);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("late-files.json"), "{").unwrap();
    let rig = sense(bb, &host, dir.path());
    assert_eq!(rig.logged("late_files_failed"), 1);
    assert_eq!(rig.post(&photo("hi")), 200);
    assert_eq!(wanted(dir.path())[0]["desc"]["guid"], "att-1");
}
