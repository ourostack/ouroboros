//! Messages BlueBubbles holds but its webhook never delivered. Both ways that happens are from
//! 2026-12-22: a photo with a caption landed in the Messages database too long after its own
//! timestamp for BlueBubbles' poller to announce it, and a text's only webhook got a 503 while
//! the daemon was restarting.

use ouro_sense_sdk::telemetry::TelemetrySink;
use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::{
    ClientError, InboundAck, InboundParams, Limits, MemorySink, NullSink, method,
};
use sense_imessage::{
    BlueBubblesApi, BlueBubblesConfig, CatchUp, IMessageConfig, IMessageSense, InboundSink,
    Webhook, WebhookConfig,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Rows = Arc<Mutex<Vec<Value>>>;

/// A BlueBubbles that answers the way 1.9.9 does: `message/query` sorted by date and without
/// messages not linked to a chat yet, `message/<guid>`, and every attachment as a JPEG.
fn bluebubbles(rows: &Rows) -> std::net::SocketAddr {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let rows = Arc::clone(rows);
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            let path = req.url().split('?').next().unwrap().to_string();
            if path.starts_with("/api/v1/attachment/") {
                let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0, 16, b'J', b'F', b'I', b'F', 0, 1];
                let _ = req.respond(tiny_http::Response::from_data(jpeg));
                continue;
            }
            let mut found: Vec<Value> = rows.lock().unwrap().clone();
            let data = if path == "/api/v1/message/query" {
                let ask: Value = serde_json::from_str(&body).unwrap();
                let id = |m: &Value| m["originalROWID"].as_u64().unwrap();
                if let Some(args) = ask["where"][0]["args"].as_object() {
                    found.retain(|m| id(m) >= args["row"].as_u64().unwrap());
                    found.sort_by_key(id);
                    found.truncate(args["rows"].as_u64().unwrap() as usize);
                    found.retain(|m| !m["chats"].as_array().unwrap().is_empty());
                }
                found.sort_by_key(|m| m["dateCreated"].as_u64());
                if ask["sort"] == "DESC" {
                    found.reverse();
                }
                found.truncate(ask["limit"].as_u64().unwrap() as usize);
                json!(found)
            } else {
                let guid = path.strip_prefix("/api/v1/message/").unwrap();
                found.into_iter().find(|m| m["guid"] == guid).unwrap()
            };
            let reply = json!({"status": 200, "data": data}).to_string();
            let _ = req.respond(tiny_http::Response::from_string(reply));
        }
    });
    addr
}

/// The host: journals each key once, and refuses everything while it restarts.
#[derive(Default)]
struct Host {
    down: AtomicBool,
    keys: Mutex<HashSet<String>>,
    got: Mutex<Vec<InboundParams>>,
}

impl Host {
    fn texts(&self) -> Vec<String> {
        let got = self.got.lock().unwrap();
        got.iter()
            .map(|p| {
                serde_json::to_value(&p.content_blocks).unwrap()[0]["text"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }
}

impl InboundSink for Host {
    fn send_inbound(&self, params: &InboundParams) -> Result<InboundAck, ClientError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(ClientError::NotConnected);
        }
        let fresh = self
            .keys
            .lock()
            .unwrap()
            .insert(params.idempotency_key.clone());
        if fresh {
            self.got.lock().unwrap().push(params.clone());
        }
        Ok(InboundAck {
            accepted: true,
            duplicate: !fresh,
            seq: None,
        })
    }
}

/// Row `id`, dated `after_ms` after now (before, when negative).
fn row(id: u64, after_ms: i64, text: &str) -> Value {
    let sent_at = ouro_sense_sdk::now_ms().saturating_add_signed(after_ms);
    json!({
        "originalROWID": id, "guid": format!("guid-{id}"), "text": text, "isFromMe": false,
        "handle": {"address": "+15550199"}, "chats": [{"guid": "any;-;+15550199"}],
        "attachments": [], "dateCreated": sent_at,
    })
}

struct Rig {
    webhook: Arc<Webhook>,
    log: Arc<MemorySink>,
    catch_up: CatchUp,
}

/// A sense process on `dir`: a second one on the same folder is that sense after a restart.
fn sense(bb: std::net::SocketAddr, host: &Arc<Host>, dir: &Path) -> Rig {
    let api = BlueBubblesApi::new(BlueBubblesConfig {
        base_url: format!("http://{bb}"),
        password: "bb-pass".into(),
        allow_loopback_http: true,
        timeout: Duration::from_secs(5),
    })
    .unwrap();
    let log = Arc::new(MemorySink::default());
    let webhook = Arc::new(Webhook::new(
        WebhookConfig {
            secret: "s".into(),
            staging_dir: dir.to_path_buf(),
            max_attachment_bytes: 1024,
        },
        Arc::new(api),
        Arc::clone(host) as Arc<dyn InboundSink>,
        Arc::clone(&log) as Arc<dyn TelemetrySink>,
    ));
    let catch_up = CatchUp::new(Arc::clone(&webhook));
    Rig {
        webhook,
        log,
        catch_up,
    }
}

impl Rig {
    fn post(&self, row: &Value) -> u16 {
        let body = json!({"type": "new-message", "data": row}).to_string();
        self.webhook.handle(Some("s"), body.as_bytes()).status
    }

    fn logged(&self, name: &str) -> usize {
        self.log.events().iter().filter(|e| e.name == name).count()
    }
}

#[test]
fn a_captioned_photo_bluebubbles_never_announced_reaches_the_host_once() {
    let rows: Rows = Arc::default();
    rows.lock().unwrap().push(row(10, -5_000, "before"));
    let bb = bluebubbles(&rows);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    let mut rig = sense(bb, &host, dir.path());
    rig.catch_up.pass();
    assert!(host.texts().is_empty(), "a first start replays no history");

    // It lands after a newer-dated message: only its row number says it is new.
    let mut photo = row(12, 6_000, "i selected but it still did this!");
    photo["attachments"] = json!([{"guid": "att-1", "mimeType": "image/heic",
        "transferName": "IMG_3335.heic", "totalBytes": 12}]);
    let newer = row(11, 9_000, "newer");
    assert_eq!(rig.post(&newer), 200);
    rows.lock().unwrap().extend([newer, photo]);

    rig.catch_up.pass();
    assert_eq!(
        host.texts(),
        ["newer"],
        "the webhook gets a pass's head start"
    );
    rig.catch_up.pass();
    rig.catch_up.pass();
    assert_eq!(host.texts(), ["newer", "i selected but it still did this!"]);
    assert_eq!(
        host.got.lock().unwrap()[1].attachments[0].mime,
        "image/jpeg"
    );
    assert_eq!(rig.logged("inbound_caught_up"), 1);
}

#[test]
fn messages_refused_while_the_daemon_restarts_arrive_in_order_even_if_the_sense_restarts_too() {
    let rows: Rows = Arc::default();
    rows.lock().unwrap().push(row(1, -5_000, "before"));
    let bb = bluebubbles(&rows);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    let mut rig = sense(bb, &host, dir.path());
    rig.catch_up.pass();

    host.down.store(true, Ordering::SeqCst);
    // More than one read, so nothing hides past the first.
    let missed: Vec<Value> = (2..450)
        .map(|i| row(i, 1_000 * i as i64, &format!("m{i}")))
        .collect();
    assert_eq!(rig.post(&missed[0]), 503);
    rows.lock().unwrap().extend(missed);
    rig.catch_up.pass();
    rig.catch_up.pass();
    assert!(host.texts().is_empty());

    host.down.store(false, Ordering::SeqCst);
    let mut rig = sense(bb, &host, dir.path());
    for _ in 0..8 {
        rig.catch_up.pass();
    }
    let want: Vec<String> = (2..450).map(|i| format!("m{i}")).collect();
    assert_eq!(host.texts(), want);
}

#[test]
fn history_a_new_mac_syncs_in_starts_no_turn() {
    let rows: Rows = Arc::default();
    let bb = bluebubbles(&rows);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    let mut rig = sense(bb, &host, dir.path());
    rig.catch_up.pass();
    rows.lock()
        .unwrap()
        .extend([row(1, -86_400_000, "yesterday"), row(2, 1_000, "now")]);
    rig.catch_up.pass();
    rig.catch_up.pass();
    assert_eq!(host.texts(), ["now"]);
}

#[test]
fn a_message_linked_to_its_chat_after_a_newer_row_was_handled_still_arrives() {
    let rows: Rows = Arc::default();
    let bb = bluebubbles(&rows);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    let mut rig = sense(bb, &host, dir.path());
    let linked = row(1, 1_000, "linked late");
    let mut unlinked = linked.clone();
    unlinked["chats"] = json!([]);
    rows.lock()
        .unwrap()
        .extend([unlinked, row(2, 2_000, "newer")]);
    for _ in 0..3 {
        rig.catch_up.pass();
    }
    assert_eq!(host.texts(), ["newer"]);
    rows.lock().unwrap()[0] = linked;
    for _ in 0..3 {
        rig.catch_up.pass();
    }
    assert_eq!(host.texts(), ["newer", "linked late"]);
}

#[test]
fn a_message_still_arrives_after_many_passes_over_a_long_history() {
    let rows: Rows = Arc::default();
    let bb = bluebubbles(&rows);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    // Far more rows than one read holds, so a place that slipped back would lose sight of the end.
    rows.lock()
        .unwrap()
        .extend((1..=1_000).map(|i| row(i, -86_400_000, "history")));
    let mut rig = sense(bb, &host, dir.path());
    for _ in 0..10 {
        rig.catch_up.pass();
    }
    let place = std::fs::read_to_string(dir.path().join("catch-up.json")).unwrap();
    assert!(place.contains("\"next_row\":1001,"), "{place}");
    rows.lock().unwrap().push(row(1_001, 1_000, "missed"));
    rig.catch_up.pass();
    rig.catch_up.pass();
    assert_eq!(host.texts(), ["missed"]);
}

#[test]
fn an_edit_reaches_the_host_though_bluebubbles_leaves_its_chat_out() {
    let rows: Rows = Arc::default();
    let mut edited = row(1, 1_000, "see you at 7");
    edited["dateEdited"] = json!(9_000);
    rows.lock().unwrap().push(edited.clone());
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    let rig = sense(bluebubbles(&rows), &host, dir.path());
    edited.as_object_mut().unwrap().remove("chats");
    let body = json!({"type": "updated-message", "data": edited}).to_string();
    assert_eq!(rig.webhook.handle(Some("s"), body.as_bytes()).status, 200);
    let got = host.got.lock().unwrap();
    assert_eq!(got[0].idempotency_key, "bb:edit:guid-1:9000");
    assert_eq!(got[0].conversation_id, "any;-;+15550199");
}

#[test]
fn an_unreadable_message_is_logged_and_does_not_hold_up_the_next() {
    let rows: Rows = Arc::default();
    let bb = bluebubbles(&rows);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    // A corrupt place file says so and starts from now.
    std::fs::write(dir.path().join("catch-up.json"), "{nope").unwrap();
    let mut rig = sense(bb, &host, dir.path());
    rig.catch_up.pass();
    assert_eq!(rig.logged("catch_up_failed"), 1);

    let mut nobody = row(1, 1_000, "from nobody");
    nobody["handle"] = Value::Null;
    rows.lock()
        .unwrap()
        .extend([nobody, row(2, 2_000, "hello")]);
    rig.catch_up.pass();
    rig.catch_up.pass();
    assert_eq!(host.texts(), ["hello"]);
    assert_eq!(rig.logged("inbound_unreadable"), 1);
}

#[test]
fn bluebubbles_being_down_is_logged_once_per_outage() {
    let nowhere = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let mut rig = sense(nowhere, &Arc::new(Host::default()), dir.path());
    rig.catch_up.pass();
    rig.catch_up.pass();
    assert_eq!(rig.logged("catch_up_failed"), 1);
}

#[test]
fn a_running_sense_delivers_a_message_no_webhook_announced() {
    let rows: Rows = Arc::default();
    let bb = bluebubbles(&rows);
    let (host, connector) = MockHost::new("tok", Limits::default(), true);
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb}"),
        "bb-pass",
        "s",
        dir.path().to_path_buf(),
    );
    cfg.catch_up_every = Duration::from_millis(50);
    let sense = IMessageSense::start(cfg, "tok", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(Duration::from_secs(10)));
    let place = dir.path().join("catch-up.json");
    while !place.exists() {
        std::thread::sleep(Duration::from_millis(10));
    }
    rows.lock()
        .unwrap()
        .push(row(1, 1_000, "no webhook for this one"));
    let frame = host.recv_method(method::INBOUND, Duration::from_secs(10));
    assert!(format!("{frame:?}").contains("no webhook for this one"));
    sense.stop();
}
