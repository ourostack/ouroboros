//! Files people send: fetched from Telegram, staged for the host, or told as missing.

#![allow(clippy::unwrap_used, clippy::panic)]

use ouro_sense_sdk::telemetry::{TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::testing::{MockConnector, MockHost};
use ouro_sense_sdk::{
    AttachmentRef, ContentBlock, Frame, InboundParams, Limits, NullSink, OffsetFile, method,
};
use sense_telegram::files::Files;
use sense_telegram::update::{IncomingFile, ParsedUpdate, parse_update};
use sense_telegram::webhook::Offset;
use sense_telegram::{TelegramApi, TelegramApiConfig, TelegramConfig, TelegramSense};
use serde_json::{Value, json};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TOKEN: &str = "123:BOTTOKEN";
const JPEG: &[u8] = b"\xFF\xD8\xFF\xE0 a small picture";
const WAIT: Duration = Duration::from_secs(20);

/// Telegram, with one file for each id it is asked for.
struct FakeTelegram {
    root: String,
    updates: Mutex<Vec<Value>>,
    /// How often `getFile` was asked.
    asked: AtomicUsize,
    /// While set, the file `slow` trickles in without end.
    trickles: AtomicBool,
}

struct Trickle(Arc<FakeTelegram>);

impl Read for Trickle {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !self.0.trickles.load(Ordering::SeqCst) {
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(20));
        // Whole buffers: the server holds back anything less.
        buf.fill(0);
        buf[..JPEG.len()].copy_from_slice(JPEG);
        Ok(buf.len())
    }
}

impl FakeTelegram {
    fn start(updates: Vec<Value>) -> Arc<Self> {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let fake = Arc::new(Self {
            root: format!("http://{}", server.server_addr().to_ip().unwrap()),
            updates: Mutex::new(updates),
            asked: AtomicUsize::new(0),
            trickles: AtomicBool::new(false),
        });
        let served = Arc::clone(&fake);
        std::thread::spawn(move || {
            for req in server.incoming_requests() {
                let fake = Arc::clone(&served);
                std::thread::spawn(move || fake.answer(req));
            }
        });
        fake
    }

    fn answer(self: Arc<Self>, mut req: tiny_http::Request) {
        let url = req.url().to_string();
        let mut body = String::new();
        let _ = req.as_reader().read_to_string(&mut body);
        let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let refuse = |status: u16, why: &str| {
            let why = json!({"ok": false, "error_code": status, "description": why});
            tiny_http::Response::from_data(why.to_string()).with_status_code(status)
        };
        if let Some(path) = url.strip_prefix(&format!("/file/bot{TOKEN}/")) {
            let whole = |bytes: &[u8]| tiny_http::Response::from_data(bytes);
            let _ = match path {
                "photos/slow.jpg" => req.respond(tiny_http::Response::new(
                    tiny_http::StatusCode(200),
                    vec![],
                    Trickle(self),
                    None,
                    None,
                )),
                "photos/big.jpg" => req.respond(whole(JPEG)),
                "voice/note.oga" => req.respond(whole(b"OggS a voice note")),
                "documents/moved" => req.respond(whole(b"").with_status_code(302)),
                _ => req.respond(refuse(502, &format!("no answer for {url}"))),
            };
            return;
        }
        let result = if url.ends_with("/getUpdates") {
            let from = body["offset"].as_u64().unwrap_or(0);
            let updates = self.updates.lock().unwrap();
            let new = updates
                .iter()
                .filter(|u| u["update_id"].as_u64() >= Some(from));
            let new: Vec<_> = new.cloned().collect();
            drop(updates);
            if new.is_empty() {
                std::thread::sleep(Duration::from_millis(20));
            }
            json!(new)
        } else if url.ends_with("/getFile") {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let path = match body["file_id"].as_str().unwrap() {
                "huge" => {
                    let _ = req.respond(refuse(400, "Bad Request: file is too big"));
                    return;
                }
                "gone" => {
                    let _ = req.respond(refuse(400, &format!("wrong file_id in {url}")));
                    return;
                }
                "slow" => "photos/slow.jpg",
                "big" => "photos/big.jpg",
                "note" => "voice/note.oga",
                "moved" => "documents/moved",
                _ => "documents/broken",
            };
            json!({ "file_path": path })
        } else {
            json!(true)
        };
        let answer = json!({"ok": true, "result": result}).to_string();
        let _ = req.respond(tiny_http::Response::from_string(answer));
    }
}

fn message(update_id: u64, with: Value) -> Value {
    let mut message = json!({
        "message_id": update_id + 1000,
        "date": 1_700_000_000,
        "from": {"id": 42, "is_bot": false},
        "chat": {"id": 42, "type": "private"}
    });
    let fields = message.as_object_mut().unwrap();
    fields.extend(with.as_object().unwrap().clone());
    json!({"update_id": update_id, "message": message})
}

fn file(id: &str) -> Value {
    json!({"file_id": id, "file_unique_id": format!("u-{id}")})
}

fn parsed(with: Value) -> (InboundParams, Option<IncomingFile>) {
    match parse_update(&message(1, with), 5).unwrap() {
        ParsedUpdate::Inbound { params, file, .. } => (*params, file),
        ParsedUpdate::Ignored { reason, .. } => panic!("ignored: {reason}"),
    }
}

fn poll(fake: &FakeTelegram, dir: &Path) -> TelegramConfig {
    let mut cfg = TelegramConfig::long_poll(TOKEN, dir.join("telegram").join("offset"));
    cfg.api_root = fake.root.clone();
    cfg.allow_loopback_http = true;
    cfg
}

fn next(host: &MockHost) -> InboundParams {
    match host.recv_method(method::INBOUND, WAIT) {
        Some(Frame::Request { params, .. }) => serde_json::from_value(params).unwrap(),
        other => panic!("no message reached the host: {other:?}"),
    }
}

/// Everything the sense logs.
#[derive(Default)]
struct Log(Mutex<String>);

impl TelemetrySink for Log {
    fn emit(&self, event: TelemetryEvent) {
        let line = serde_json::to_string(&event).unwrap();
        self.0.lock().unwrap().push_str(&line);
    }
}

#[test]
fn every_kind_of_file_is_found_with_what_telegram_says_of_it() {
    let sizes = json!([
        {"file_id": "small", "width": 90, "height": 60},
        {"file_id": "big", "file_unique_id": "u", "width": 1280, "height": 853, "file_size": 9},
        {"file_id": "middle", "width": 320, "height": 213}
    ]);
    let (params, photo) = parsed(json!({"photo": sizes, "caption": " the garden "}));
    let photo = photo.unwrap();
    assert_eq!((photo.id.as_str(), photo.what), ("big", "photo"));
    assert_eq!(photo.bytes, Some(9));
    let words = ContentBlock::Text {
        text: "the garden".into(),
    };
    assert_eq!(params.content_blocks, vec![words]);

    for (field, what) in [
        ("voice", "voice note"),
        ("video_note", "video note"),
        ("video", "video"),
        ("audio", "audio"),
        ("document", "document"),
    ] {
        let (params, found) = parsed(json!({field: file("f")}));
        assert_eq!(found.unwrap().what, what);
        assert_eq!(params.content_blocks, vec![]);
    }
    // Telegram sends an animation as a document too.
    let both = json!({"document": file("f"), "animation": file("f")});
    assert_eq!(parsed(both).1.unwrap().what, "animation");

    let sticker = json!({"sticker": {"file_id": "s", "is_animated": true, "emoji": "🙂"}});
    let (params, sticker) = parsed(sticker);
    assert_eq!(sticker.unwrap().name.as_deref(), Some("sticker.tgs"));
    let says = ContentBlock::Text {
        text: "[sticker 🙂]".into(),
    };
    assert_eq!(params.content_blocks, vec![says]);

    let neither = parse_update(&message(1, json!({"photo": []})), 5).unwrap();
    assert!(matches!(neither, ParsedUpdate::Ignored { .. }));
}

#[test]
fn what_people_send_arrives_in_order_and_what_is_missing_is_told() {
    let film = json!({"file_id": "huge", "file_name": "film.mp4", "file_size": 36_700_160});
    let fake = FakeTelegram::start(vec![
        message(1, json!({"photo": [file("big")], "caption": "look"})),
        message(2, json!({"voice": file("note")})),
        message(3, json!({"video": film})),
        message(4, json!({"document": file("gone")})),
        message(5, json!({"document": file("moved")})),
        message(
            6,
            json!({"document": file("broken"), "caption": "the bill"}),
        ),
        message(7, json!({"text": "and that is all"})),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let log = Arc::new(Log::default());
    let (host, connector) = MockHost::new("tok-tg", Limits::default(), true);
    let sink = Arc::clone(&log) as Arc<dyn TelemetrySink>;
    let cfg = poll(&fake, dir.path());
    let sense = TelegramSense::start(cfg, "tok-tg", Arc::new(connector), sink).unwrap();
    let got: Vec<_> = (1..=7).map(|_| next(&host)).collect();
    sense.stop();

    let staged = |at: usize| -> &AttachmentRef { &got[at].attachments[0] };
    let picture = staged(0);
    assert_eq!(picture.mime, "image/jpeg");
    assert_eq!(picture.name.as_deref(), Some("photo.jpg"));
    assert_eq!(picture.bytes, JPEG.len() as u64);
    let path = Path::new(picture.path.as_deref().unwrap());
    assert!(path.starts_with(dir.path().join("telegram").join("staging")));
    assert_eq!(std::fs::read(path).unwrap(), JPEG);
    assert_eq!(got[0].content_blocks.len(), 1);
    assert_eq!(staged(1).mime, "audio/ogg");
    assert_eq!(staged(1).name.as_deref(), Some("voice note.ogg"));
    assert!(got[0].transport_meta["attachment_errors"].is_null());

    for (at, name, reason) in [
        (2, "film.mp4", "it is too big (35.0 MB)"),
        (3, "document", "wrong file_id"),
        (4, "document", "HTTP 302"),
        (5, "document", "HTTP 502"),
    ] {
        assert!(got[at].attachments.is_empty());
        let missing = &got[at].transport_meta["attachment_errors"][0];
        assert_eq!(missing["name"], name);
        let said = missing["reason"].as_str().unwrap();
        assert!(said.contains(reason), "{said}");
    }
    assert_eq!(got[5].content_blocks.len(), 1);
    assert_eq!(got[6].idempotency_key, "tg:7:msg:1007");
    // The broken one was asked for again before it was given up.
    assert_eq!(fake.asked.load(Ordering::SeqCst), 7);

    let told = format!("{} {got:?}", log.0.lock().unwrap());
    assert!(told.contains("file_not_fetched"), "{told}");
    assert!(!told.contains("BOTTOKEN"), "{told}");
    let left = std::fs::read_dir(path.parent().unwrap()).unwrap();
    assert_eq!(left.count(), 2, "only whole files are kept");
}

#[test]
fn a_message_whose_file_was_on_its_way_when_the_sense_stopped_comes_again() {
    let photo = message(9, json!({"photo": [file("slow")], "caption": "look"}));
    let fake = FakeTelegram::start(vec![photo]);
    fake.trickles.store(true, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let (host, connector) = MockHost::new("tok-tg", Limits::default(), true);
    let start = |connector: MockConnector| {
        let cfg = poll(&fake, dir.path());
        TelegramSense::start(cfg, "tok-tg", Arc::new(connector), Arc::new(NullSink)).unwrap()
    };
    let sense = start(connector);
    let part = dir.path().join("telegram/staging/9-u-slow.part");
    let deadline = std::time::Instant::now() + WAIT;
    while !std::fs::metadata(&part).is_ok_and(|m| m.len() > 0) {
        assert!(std::time::Instant::now() < deadline, "no download began");
        std::thread::sleep(Duration::from_millis(10));
    }
    sense.stop();
    let early = host.recv_method(method::INBOUND, Duration::from_millis(100));
    assert!(early.is_none(), "{early:?}");
    let offset = OffsetFile::<Offset>::new(dir.path().join("telegram").join("offset"));
    assert!(offset.load().unwrap().is_none());

    // It ends the next time, after a few more bytes.
    let (host, connector) = MockHost::new("tok-tg", Limits::default(), true);
    let sense = start(connector);
    std::thread::sleep(Duration::from_millis(200));
    fake.trickles.store(false, Ordering::SeqCst);
    let got = next(&host);
    assert_eq!(got.attachments.len(), 1, "{got:?}");
    assert_eq!(got.idempotency_key, "tg:9:msg:1009");
    sense.stop();
}

#[test]
fn a_message_the_host_could_not_take_yet_keeps_its_file() {
    let fake = FakeTelegram::start(vec![]);
    let dir = tempfile::tempdir().unwrap();
    let files = |dir| {
        let api = TelegramApi::new(TelegramApiConfig {
            api_root: fake.root.clone(),
            bot_token: TOKEN.into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        });
        let api = Arc::new(api.unwrap());
        Files::new(api, dir, Arc::new(NullSink), Arc::default())
    };
    let kept = files(Some(dir.path().to_path_buf()));
    let (blank, photo) = parsed(json!({"photo": [file("big")]}));
    let photo = photo.unwrap();
    for _ in 0..3 {
        let mut params = blank.clone();
        assert!(kept.attach(1, &photo, &mut params));
        assert_eq!(params.attachments.len(), 1);
    }
    assert_eq!(fake.asked.load(Ordering::SeqCst), 1);

    let mut params = blank;
    assert!(files(None).attach(1, &photo, &mut params));
    let missing = &params.transport_meta["attachment_errors"][0];
    let said = missing["reason"].as_str().unwrap();
    assert!(said.contains("--staging-dir"), "{said}");
}

#[test]
fn a_webhook_message_brings_its_file() {
    let fake = FakeTelegram::start(vec![]);
    let dir = tempfile::tempdir().unwrap();
    let (host, connector) = MockHost::new("tok-tg", Limits::default(), true);
    let mut cfg = TelegramConfig::webhook(TOKEN, "127.0.0.1:0", "hook-secret");
    cfg.api_root = fake.root.clone();
    cfg.allow_loopback_http = true;
    cfg.staging_dir = Some(dir.path().join("staging"));
    let sense =
        TelegramSense::start(cfg, "tok-tg", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(WAIT));
    let url = format!("http://{}/webhook", sense.local_addr().unwrap());
    let sent = ureq::post(&url)
        .set("X-Telegram-Bot-Api-Secret-Token", "hook-secret")
        .send_string(&message(3, json!({"photo": [file("big")]})).to_string());
    assert_eq!(sent.unwrap().status(), 200);
    assert_eq!(next(&host).attachments[0].mime, "image/jpeg");
    sense.stop();
}

/// The port is taken, so a start that gets past its address stops there.
#[test]
fn the_program_takes_plain_http_on_this_computer_only() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("secret");
    std::fs::write(&secret, "made-up").unwrap();
    let says = |root: &str| {
        let mut run = std::process::Command::new(env!("CARGO_BIN_EXE_sense-telegram"));
        for flag in ["--token-file", "--bot-token-file", "--webhook-secret-file"] {
            run.arg(flag).arg(&secret);
        }
        run.arg("--sense-socket").arg(dir.path().join("none.sock"));
        run.arg("--listen")
            .arg(taken.local_addr().unwrap().to_string());
        let out = run.args(["--api-root", root]).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    for root in ["http://127.0.0.1:9", "http://localhost:9", "http://[::1]:9"] {
        let said = says(root);
        assert!(said.contains("cannot start: bind "), "{root}: {said}");
    }
    for root in [
        "http://api.telegram.org",
        "http://192.0.2.7:8081",
        "http://localhost.example.com",
        "http://127.0.0.1@example.com",
    ] {
        let said = says(root);
        assert!(said.contains("only on loopback"), "{root}: {said}");
    }
}
