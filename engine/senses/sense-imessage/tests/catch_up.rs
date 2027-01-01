//! Messages BlueBubbles holds but its webhook never delivered. Both ways that happens are from
//! 2026-12-22: a photo with a caption landed in the Messages database too long after its own
//! timestamp for BlueBubbles' poller to announce it, and a text's only webhook got a 503 while
//! the daemon was restarting.

use ouro_sense_sdk::telemetry::TelemetrySink;
use ouro_sense_sdk::testing::{MockHost, PATIENCE};
use ouro_sense_sdk::{
    ClientError, Frame, HostMeta, InboundAck, InboundParams, Limits, MemorySink, NullSink,
    SenseHandler, TypingParams, TypingState, method,
};
use sense_imessage::{
    BlueBubblesApi, BlueBubblesConfig, CatchUp, IMessageConfig, IMessageSense, InboundSink,
    Webhook, WebhookConfig,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
            let reply = if path == "/api/v1/message/query" {
                let ask: Value = serde_json::from_str(&body).unwrap();
                let id = |m: &Value| m["originalROWID"].as_u64().unwrap();
                if let Some(args) = ask["where"][0]["args"].as_object() {
                    found.retain(|m| id(m) >= args["row"].as_u64().unwrap());
                    if let Some(end) = args.get("end") {
                        found.retain(|m| id(m) <= end.as_u64().unwrap());
                    }
                }
                if ask["with"]
                    .as_array()
                    .is_some_and(|with| with.contains(&json!("chat")))
                {
                    found.retain(|m| !m["chats"].as_array().unwrap().is_empty());
                }
                found.sort_by_key(|m| m["dateCreated"].as_u64());
                if ask["sort"] != "ASC" {
                    found.reverse();
                }
                let total = found.len();
                let limit = ask["limit"].as_u64().unwrap() as usize;
                found.truncate(limit);
                json!({"status": 200, "data": found, "metadata": {
                    "offset": 0, "limit": limit, "total": total, "count": found.len()
                }})
            } else {
                let guid = path.strip_prefix("/api/v1/message/").unwrap();
                json!({"status": 200, "data": found.into_iter().find(|m| m["guid"] == guid).unwrap()})
            };
            let _ = req.respond(tiny_http::Response::from_string(reply.to_string()));
        }
    });
    addr
}

/// Only the query shapes this fixture implements; this is not the full BlueBubbles grammar.
fn fixture_filter(ask: &Value, validate: bool) -> Option<(u64, Option<u64>, Option<usize>)> {
    let fields = ask.as_object()?;
    if fields
        .keys()
        .any(|key| !matches!(key.as_str(), "where" | "with" | "limit" | "sort"))
        || fields
            .get("sort")
            .is_some_and(|sort| sort != "ASC" && sort != "DESC")
        || fields.get("with").is_some_and(|with| {
            with.as_array().is_none_or(|parts| {
                parts
                    .iter()
                    .any(|part| part != "chat" && part != "attachment")
            })
        })
    {
        return None;
    }
    let clauses = ask["where"].as_array()?;
    if clauses.len() != 1 || ask["limit"].as_u64().is_none_or(|n| n == 0 || n > 200) {
        return None;
    }
    let clause = clauses[0].as_object()?;
    if clause.len() != 2 {
        return None;
    }
    let statement = clause.get("statement")?.as_str()?;
    let args = clause.get("args")?.as_object()?;
    let row = args.get("row")?.as_u64()?;
    match statement {
        "message.ROWID >= :row" if args.len() == 1 => Some((row, None, None)),
        "message.ROWID >= :row AND message.ROWID <= :end" if args.len() == 2 => {
            Some((row, Some(args.get("end")?.as_u64()?), None))
        }
        "message.ROWID IN (SELECT ROWID FROM message WHERE ROWID >= :row ORDER BY ROWID LIMIT :rows)"
            if !validate && args.len() == 2 =>
        {
            let rows = usize::try_from(args.get("rows")?.as_u64()?).ok()?;
            (rows > 0 && rows <= 200).then_some((row, None, Some(rows)))
        }
        _ => None,
    }
}

/// A disposable query endpoint with a restricted subset of either version's query behavior.
struct QueryServer {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    requests: Arc<AtomicUsize>,
    refuse: Arc<AtomicBool>,
    partial: Arc<AtomicBool>,
    duplicate: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl QueryServer {
    fn new(rows: &Rows, validate: bool) -> Self {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(AtomicUsize::new(0));
        let refuse = Arc::new(AtomicBool::new(false));
        let partial = Arc::new(AtomicBool::new(false));
        let duplicate = Arc::new(AtomicBool::new(false));
        let rows = Arc::clone(rows);
        let stopping = Arc::clone(&stop);
        let count = Arc::clone(&requests);
        let refusing = Arc::clone(&refuse);
        let partial_page = Arc::clone(&partial);
        let duplicate_row = Arc::clone(&duplicate);
        let thread = std::thread::spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                let Some(mut req) = server.recv_timeout(Duration::from_millis(20)).unwrap() else {
                    continue;
                };
                let mut body = String::new();
                req.as_reader().read_to_string(&mut body).unwrap();
                let ask: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let filter = fixture_filter(&ask, validate);
                if refusing.load(Ordering::SeqCst) || filter.is_none() {
                    let error = if ask["where"][0]["statement"]
                        .as_str()
                        .is_some_and(|statement| statement.contains("SELECT"))
                    {
                        "where[0]: unexpected \"SELECT\""
                    } else {
                        "unsupported fixture query"
                    };
                    let _ = req.respond(
                        tiny_http::Response::from_string(
                            json!({"status": 400, "error": error}).to_string(),
                        )
                        .with_status_code(400),
                    );
                    count.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
                let Some((row, end, legacy_limit)) = filter else {
                    continue;
                };
                let mut found = rows.lock().unwrap().clone();
                found.retain(|m| {
                    let id = m["originalROWID"].as_u64().unwrap();
                    id >= row && end.is_none_or(|end| id <= end)
                });
                if let Some(limit) = legacy_limit {
                    found.sort_by_key(|m| m["originalROWID"].as_u64().unwrap());
                    found.truncate(limit);
                }
                if ask["with"]
                    .as_array()
                    .is_some_and(|with| with.contains(&json!("chat")))
                {
                    found.retain(|m| !m["chats"].as_array().unwrap().is_empty());
                }
                found.sort_by_key(|m| m["dateCreated"].as_u64());
                if ask["sort"] != "ASC" {
                    found.reverse();
                }
                let total = found.len();
                let limit = ask["limit"].as_u64().unwrap() as usize;
                found.truncate(limit);
                let mut total = total;
                if limit == 200 && !found.is_empty() && partial_page.swap(false, Ordering::SeqCst) {
                    found.pop();
                }
                if limit == 200 && !found.is_empty() && duplicate_row.swap(false, Ordering::SeqCst)
                {
                    found.push(found[0].clone());
                    total = found.len();
                }
                let reply = json!({"status": 200, "metadata": {
                    "offset": 0, "limit": limit, "total": total, "count": found.len()
                }, "data": found});
                let _ = req.respond(tiny_http::Response::from_string(reply.to_string()));
                // Readiness must mean the empty response can no longer include a later insertion.
                count.fetch_add(1, Ordering::SeqCst);
            }
        });
        Self {
            addr,
            stop,
            requests,
            refuse,
            partial,
            duplicate,
            thread: Some(thread),
        }
    }
}

impl Drop for QueryServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take()
            && let Err(error) = thread.join()
            && !std::thread::panicking()
        {
            std::panic::resume_unwind(error);
        }
    }
}

/// The host: journals each key once, and refuses everything while it restarts.
#[derive(Default)]
pub(crate) struct Host {
    pub(crate) down: AtomicBool,
    keys: Mutex<HashSet<String>>,
    pub(crate) got: Mutex<Vec<InboundParams>>,
}

impl Host {
    pub(crate) fn texts(&self) -> Vec<String> {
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
pub(crate) fn row(id: u64, after_ms: i64, text: &str) -> Value {
    let sent_at = ouro_sense_sdk::now_ms().saturating_add_signed(after_ms);
    json!({
        "originalROWID": id, "guid": format!("guid-{id}"), "text": text, "isFromMe": false,
        "handle": {"address": "+15550199"}, "chats": [{"guid": "any;-;+15550199"}],
        "attachments": [], "dateCreated": sent_at,
    })
}

pub(crate) struct Rig {
    pub(crate) webhook: Arc<Webhook>,
    log: Arc<MemorySink>,
    catch_up: CatchUp,
    now: u64,
}

/// A sense process on `dir`: a second one on the same folder is that sense after a restart.
pub(crate) fn sense(bb: std::net::SocketAddr, host: &Arc<Host>, dir: &Path) -> Rig {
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
        now: ouro_sense_sdk::now_ms(),
    }
}

impl Rig {
    fn pass(&mut self) {
        self.now += 1_000;
        self.catch_up.poll(self.now, Duration::ZERO, false);
    }

    pub(crate) fn post(&self, row: &Value) -> u16 {
        let body = json!({"type": "new-message", "data": row}).to_string();
        self.webhook.handle(Some("s"), body.as_bytes()).status
    }
}

#[test]
fn catch_up_works_on_both_versions_across_sparse_rows_and_dates() {
    for validate in [false, true] {
        let rows: Rows = Arc::default();
        rows.lock().unwrap().extend([
            row(10, -5_000, "history"),
            row(20, -10_000, "backdated history"),
        ]);
        let bb = QueryServer::new(&rows, validate);
        let host = Arc::new(Host::default());
        let dir = tempfile::tempdir().unwrap();
        let mut rig = sense(bb.addr, &host, dir.path());
        rig.pass();
        assert_eq!(rig.logged("catch_up_failed"), 0, "initial query refused");
        let place = std::fs::read_to_string(dir.path().join("catch-up.json")).unwrap();
        assert!(place.contains("\"next_row\":21,"), "{place}");

        let mut missed: Vec<Value> = (0..220)
            .map(|n| row(1_000_000 + n, 300_000 - n as i64, &format!("m{n}")))
            .collect();
        missed.push(row(2_000_000, 1_000, "backdated high row"));
        rows.lock().unwrap().extend(missed);
        for _ in 0..10 {
            rig.pass();
        }
        let expected: Vec<String> = (0..220)
            .map(|n| format!("m{n}"))
            .chain(["backdated high row".to_string()])
            .collect();
        assert_eq!(host.texts(), expected, "version validator={validate}");
        assert_eq!(rig.logged("catch_up_failed"), 0);
        assert!(
            bb.requests.load(Ordering::SeqCst) < 400,
            "sparse search is bounded"
        );
    }
}

#[test]
fn refusal_partial_pages_and_duplicate_rows_hold_the_cursor_and_recover_after_restart() {
    let rows: Rows = Arc::default();
    rows.lock().unwrap().push(row(1, -5_000, "history"));
    let bb = QueryServer::new(&rows, true);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    let mut rig = sense(bb.addr, &host, dir.path());
    rig.pass();
    rows.lock()
        .unwrap()
        .extend([row(1_000, 2_000, "first"), row(1_001, 1_000, "second")]);
    let path = dir.path().join("catch-up.json");
    let before = std::fs::read_to_string(&path).unwrap();

    bb.refuse.store(true, Ordering::SeqCst);
    rig.pass();
    rig.pass();
    let problem = rig.catch_up.problem().unwrap();
    assert!(problem.contains("BlueBubbles could not return its messages"));
    assert!(!problem.contains("cannot be reached"));
    assert_eq!(
        rig.logged("catch_up_failed"),
        1,
        "one visible warning per outage"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    bb.refuse.store(false, Ordering::SeqCst);
    bb.partial.store(true, Ordering::SeqCst);
    rig.pass();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    bb.duplicate.store(true, Ordering::SeqCst);
    rig.pass();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    assert!(host.texts().is_empty());

    host.down.store(true, Ordering::SeqCst);
    rig.pass();
    assert!(rig.catch_up.problem().is_none());
    let waiting = std::fs::read_to_string(&path).unwrap();
    rig.pass();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), waiting);
    assert!(host.texts().is_empty());
    host.down.store(false, Ordering::SeqCst);
    let mut restarted = sense(bb.addr, &host, dir.path());
    for _ in 0..4 {
        restarted.pass();
    }
    assert_eq!(host.texts(), ["first", "second"]);
}

#[test]
fn restart_only_rewinds_when_the_database_has_started_over() {
    let rows: Rows = Arc::default();
    rows.lock().unwrap().push(row(99, -5_000, "history"));
    let bb = QueryServer::new(&rows, true);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    let mut rig = sense(bb.addr, &host, dir.path());
    rig.pass();

    *rows.lock().unwrap() = vec![row(70, -5_000, "still nearby")];
    let mut restarted = sense(bb.addr, &host, dir.path());
    restarted.pass();
    let place = std::fs::read_to_string(dir.path().join("catch-up.json")).unwrap();
    assert!(place.contains("\"next_row\":100,"), "{place}");

    *rows.lock().unwrap() = vec![row(10, -5_000, "rebuilt")];
    let mut rebuilt = sense(bb.addr, &host, dir.path());
    rebuilt.pass();
    let place = std::fs::read_to_string(dir.path().join("catch-up.json")).unwrap();
    assert!(place.contains("\"next_row\":11,"), "{place}");
}

#[test]
fn a_late_link_survives_a_sparse_jump_and_an_immediate_restart() {
    for restart in [false, true] {
        let rows: Rows = Arc::default();
        let bb = QueryServer::new(&rows, true);
        let host = Arc::new(Host::default());
        let dir = tempfile::tempdir().unwrap();
        let mut rig = sense(bb.addr, &host, dir.path());
        rig.pass();

        let linked = row(1, 1_000, "linked late");
        let mut unlinked = linked.clone();
        unlinked["chats"] = json!([]);
        rows.lock()
            .unwrap()
            .extend([unlinked, row(2, 2_000, "second")]);
        for _ in 0..3 {
            rig.pass();
        }
        assert_eq!(host.texts(), ["second"]);
        let path = dir.path().join("catch-up.json");
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("\"next_row\":3,")
        );

        {
            let mut rows = rows.lock().unwrap();
            rows[0] = linked;
            rows.push(row(1_000_000, 3_000, "far ahead"));
        }
        rig.pass();
        assert_eq!(
            host.texts(),
            ["second"],
            "both new sightings give the webhook a head start"
        );
        let place = std::fs::read_to_string(&path).unwrap();
        assert!(place.contains("\"next_row\":3,"), "{place}");

        if restart {
            rig = sense(bb.addr, &host, dir.path());
        }
        for _ in 0..4 {
            rig.pass();
        }
        assert_eq!(host.texts(), ["second", "linked late", "far ahead"]);
    }
}

#[test]
fn strict_stand_in_refuses_unknown_and_missing_query_shapes() {
    let rows: Rows = Arc::default();
    rows.lock().unwrap().push(row(1, 1_000, "fixture"));
    let bb = QueryServer::new(&rows, true);
    for ask in [
        json!({"limit": 1}),
        json!({"where": [{"statement": "message.ROWID >= :row"}], "limit": 1}),
        json!({"where": [{"statement": "message.ROWID > :row", "args": {"row": 0}}], "limit": 1}),
        json!({"where": [{"statement": "MESSAGE.ROWID >= :row", "args": {"row": 0}}], "limit": 1}),
        json!({"where": [{"statement": "message.ROWID  >= :row", "args": {"row": 0}}], "limit": 1}),
        json!({"where": [{"statement": "message.ROWID >= :row", "args": {"row": 0, "extra": 1}}], "limit": 1}),
        json!({"where": [{"statement": "message.ROWID >= :row", "args": {"row": 0}}], "limit": 1, "with": ["unknown"]}),
        json!({"where": [{"statement": "message.ROWID >= :row", "args": {"row": 0}}], "limit": 1, "offset": 1}),
        json!({"where": [{"statement": "message.ROWID IN (SELECT ROWID FROM message WHERE ROWID >= :row ORDER BY ROWID LIMIT :rows)", "args": {"row": 0, "rows": 200}}], "limit": 200}),
    ] {
        let response = ureq::post(&format!("http://{}/api/v1/message/query", bb.addr))
            .set("Content-Type", "application/json")
            .send_string(&ask.to_string());
        assert!(
            matches!(response, Err(ureq::Error::Status(400, _))),
            "{ask}"
        );
    }
}

impl Rig {
    pub(crate) fn logged(&self, name: &str) -> usize {
        self.log.events().iter().filter(|e| e.name == name).count()
    }
}

#[test]
fn a_single_mac_catches_a_text_visible_at_54_seconds_after_the_path_recovers() {
    let rows: Rows = Arc::default();
    let bb = QueryServer::new(&rows, true);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    let sent = ouro_sense_sdk::now_ms() - 120_000;
    std::fs::write(
        dir.path().join("catch-up.json"),
        json!({"next_row":0, "since_ms":sent-1}).to_string(),
    )
    .unwrap();
    let mut rig = sense(bb.addr, &host, dir.path());
    let interval = Duration::from_secs(10);
    let mut late = row(1, 0, "still there?");
    late["dateCreated"] = json!(sent);
    let mut elapsed = 0;
    let mut released = false;
    // The local server answers throughout. A healthy, quiet connection and the
    // first retry give no evidence of a stall. Push resumes at 52s, but the
    // first row only shows up at 54s, without a webhook.
    while host.texts().is_empty() && elapsed < 60_000 {
        if elapsed >= 54_000 && !released {
            rows.lock().unwrap().push(late.clone());
            released = true;
        }
        let delay = rig.catch_up.poll(
            sent + elapsed,
            interval,
            (20_000..52_000).contains(&elapsed),
        );
        if elapsed < 20_000 {
            assert_eq!(delay, interval);
        }
        if !released || elapsed == 54_000 {
            assert!(host.texts().is_empty(), "wait for a second sighting");
        }
        if !host.texts().is_empty() {
            break;
        }
        assert!(!delay.is_zero());
        elapsed += delay.as_millis() as u64;
    }
    assert!((54_000..60_000).contains(&elapsed));
    assert_eq!(host.texts(), ["still there?"]);
    assert_eq!(rig.post(&late), 200);
    rig.pass();
    assert_eq!(host.texts(), ["still there?"]);
    assert_eq!(rig.logged("inbound_caught_up"), 1);
    assert_eq!(rig.catch_up.poll(sent + 80_000, interval, false), interval);
    assert!(rig.catch_up.poll(sent + 90_000, interval, true) < interval);
    assert_eq!(rig.catch_up.poll(sent + 150_000, interval, true), interval);
    bb.refuse.store(true, Ordering::SeqCst);
    rig.catch_up.poll(sent + 160_000, interval, false);
    assert_eq!(rig.catch_up.poll(sent + 170_000, interval, true), interval);
}

#[test]
fn a_caught_up_message_says_when_it_was_sent_and_last_missing() {
    let rows: Rows = Arc::default();
    rows.lock().unwrap().push(row(1, -5_000, "before"));
    let bb = bluebubbles(&rows);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    let caught = |rig: &Rig| -> Vec<(Value, Value)> {
        let events = rig.log.events();
        let of_kind = events.iter().filter(|e| e.name == "inbound_caught_up");
        of_kind
            .map(|e| (e.attrs["sent_ms"].clone(), e.attrs["absent_ms"].clone()))
            .collect()
    };

    let mut rig = sense(bb, &host, dir.path());
    rig.pass();
    rig.pass();
    let last_without = rig.now;
    // The second is further on than the look that finds the first can read.
    let (first, far) = (row(2, 1_000, "first"), row(900, 2_000, "far"));
    rows.lock().unwrap().extend([first.clone(), far.clone()]);
    for _ in 0..4 {
        rig.pass();
    }
    assert_eq!(host.texts(), ["first", "far"]);
    assert_eq!(
        caught(&rig),
        [
            (first["dateCreated"].clone(), json!(last_without)),
            (far["dateCreated"].clone(), Value::Null),
        ]
    );

    // One that came while the sense was down was never seen missing.
    let down = row(901, 3_000, "while down");
    rows.lock().unwrap().push(down.clone());
    let mut rig = sense(bb, &host, dir.path());
    rig.pass();
    rig.pass();
    assert_eq!(caught(&rig), [(down["dateCreated"].clone(), Value::Null)]);
}

#[test]
fn a_captioned_photo_bluebubbles_never_announced_reaches_the_host_once() {
    let rows: Rows = Arc::default();
    rows.lock().unwrap().push(row(10, -5_000, "before"));
    let bb = bluebubbles(&rows);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    let mut rig = sense(bb, &host, dir.path());
    rig.pass();
    assert!(host.texts().is_empty(), "a first start replays no history");

    // It lands after a newer-dated message: only its row number says it is new.
    let mut photo = row(12, 6_000, "i selected but it still did this!");
    photo["attachments"] = json!([{"guid": "att-1", "mimeType": "image/heic",
        "transferName": "IMG_3335.heic", "totalBytes": 12}]);
    let newer = row(11, 9_000, "newer");
    assert_eq!(rig.post(&newer), 200);
    rows.lock().unwrap().extend([newer, photo]);

    rig.pass();
    assert_eq!(
        host.texts(),
        ["newer"],
        "the webhook gets a pass's head start"
    );
    rig.pass();
    rig.pass();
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
    rig.pass();

    host.down.store(true, Ordering::SeqCst);
    // More than one read, so nothing hides past the first.
    let missed: Vec<Value> = (2..450)
        .map(|i| row(i, 1_000 * i as i64, &format!("m{i}")))
        .collect();
    assert_eq!(rig.post(&missed[0]), 503);
    rows.lock().unwrap().extend(missed);
    rig.pass();
    rig.pass();
    assert!(host.texts().is_empty());

    host.down.store(false, Ordering::SeqCst);
    let mut rig = sense(bb, &host, dir.path());
    for _ in 0..8 {
        rig.pass();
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
    rig.pass();
    rows.lock()
        .unwrap()
        .extend([row(1, -86_400_000, "yesterday"), row(2, 1_000, "now")]);
    rig.pass();
    rig.pass();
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
        rig.pass();
    }
    assert_eq!(host.texts(), ["newer"]);
    rows.lock().unwrap()[0] = linked;
    for _ in 0..3 {
        rig.pass();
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
        rig.pass();
    }
    let place = std::fs::read_to_string(dir.path().join("catch-up.json")).unwrap();
    assert!(place.contains("\"next_row\":1001,"), "{place}");
    rows.lock().unwrap().push(row(1_001, 1_000, "missed"));
    rig.pass();
    rig.pass();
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
    rig.pass();
    assert_eq!(rig.logged("catch_up_failed"), 1);

    let mut nobody = row(1, 1_000, "from nobody");
    nobody["handle"] = Value::Null;
    rows.lock()
        .unwrap()
        .extend([nobody, row(2, 2_000, "hello")]);
    rig.pass();
    rig.pass();
    assert_eq!(host.texts(), ["hello"]);
    assert_eq!(rig.logged("inbound_unreadable"), 1);
}

#[test]
fn bluebubbles_being_down_is_logged_once_per_outage() {
    let nowhere = listen_on_own_port().local_addr().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut rig = sense(nowhere, &Arc::new(Host::default()), dir.path());
    rig.pass();
    rig.pass();
    assert_eq!(rig.logged("catch_up_failed"), 1);
}

/// A listener on a port no other test is given, even once this one lets go of it. A stand-in that
/// asks for any free port could get that one, and would then answer as this test's BlueBubbles.
/// Linux, macOS and Windows hand out ports from 32768 up.
pub(crate) fn listen_on_own_port() -> std::net::TcpListener {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    (0..10_000)
        .find_map(|_| {
            let nth = std::process::id().wrapping_add(NEXT.fetch_add(1, Ordering::SeqCst));
            let port = 20_000 + (nth % 10_000) as u16;
            std::net::TcpListener::bind(("127.0.0.1", port)).ok()
        })
        .expect("a free port")
}

/// Answers every call well, and with 500 for a message list when `refuse_list`.
/// `calls` gets each call's method and path.
fn serve(
    server: tiny_http::Server,
    refuse_list: bool,
    calls: Arc<Mutex<Vec<String>>>,
) -> (Arc<AtomicBool>, std::thread::JoinHandle<()>) {
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = Arc::clone(&stop);
    let thread = std::thread::spawn(move || {
        while !stopping.load(Ordering::SeqCst) {
            if let Some(mut req) = server.recv_timeout(Duration::from_millis(10)).unwrap() {
                let mut body = String::new();
                req.as_reader().read_to_string(&mut body).unwrap();
                let ask: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let reply = json!({"status": 200, "data": [], "metadata": {
                    "offset": 0, "count": 0, "total": 0, "limit": ask["limit"]
                }});
                let call = format!("{} {}", req.method(), req.url());
                let refused = refuse_list && call.contains("/message/query");
                calls.lock().unwrap().push(call);
                let reply = tiny_http::Response::from_string(reply.to_string())
                    .with_status_code(if refused { 500 } else { 200 });
                let _ = req.respond(reply);
            }
        }
    });
    (stop, thread)
}

/// The next heartbeat with this `status` whose detail, if any, contains `says`. None may show the password.
fn health(host: &MockHost, status: &str, says: &str) -> Value {
    let deadline = std::time::Instant::now() + PATIENCE;
    let mut last = Value::Null;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let frame = host.recv_method(method::HEALTH, left).unwrap_or_else(|| {
            panic!("no heartbeat said {status:?} with {says:?} in time; the last one said {last}")
        });
        if let Frame::Notification { params, .. } = frame {
            let detail = params["detail"].as_str().unwrap_or_default();
            assert!(!detail.contains("bb-pass"), "{detail}");
            if params["status"] == status && detail.contains(says) {
                return params;
            }
            last = json!({"status": params["status"], "detail": params["detail"]});
        }
    }
}

/// A running sense on `addr`'s BlueBubbles that looks for missed messages every 50 ms.
fn running(addr: std::net::SocketAddr, dir: &std::path::Path) -> (MockHost, IMessageSense) {
    let limits = Limits {
        heartbeat_interval_ms: 50,
        ..Limits::default()
    };
    let (host, connector) = MockHost::new("tok", limits, true);
    let mut cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{addr}"),
        "bb-pass",
        "s",
        dir.to_path_buf(),
    );
    cfg.catch_up_every = Duration::from_millis(50);
    // A request can reach a stand-in BlueBubbles just as it stops, and then nothing answers it.
    cfg.request_timeout = Duration::from_millis(500);
    let sense = IMessageSense::start(cfg, "tok", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    (host, sense)
}

#[test]
fn sense_reports_bluebubbles_down_and_recovers_when_it_returns() {
    let server = tiny_http::Server::from_listener(listen_on_own_port(), None).unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let (stop, thread) = serve(server, false, Arc::default());
    let dir = tempfile::tempdir().unwrap();
    let (host, sense) = running(addr, dir.path());
    crate::patience::until("catch-up starts", || {
        dir.path().join("catch-up.json").exists()
    });

    stop.store(true, Ordering::SeqCst);
    thread.join().unwrap();
    let down = health(&host, "error", "BlueBubbles cannot be reached");
    let detail = down["detail"].as_str().unwrap();
    assert!(detail.contains("ouro doctor"), "{detail}");

    let (stop, thread) = serve(
        tiny_http::Server::http(addr).unwrap(),
        false,
        Arc::default(),
    );
    let recovered = health(&host, "running", "");
    assert!(recovered["detail"].is_null());
    assert_eq!(sense.send_health().snapshot().consecutive_send_failures, 0);
    sense.stop();
    stop.store(true, Ordering::SeqCst);
    thread.join().unwrap();
}

#[test]
fn an_unreadable_message_list_leaves_typing_up_while_replies_still_work() {
    let calls: Arc<Mutex<Vec<String>>> = Arc::default();
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let (stop, thread) = serve(server, true, Arc::clone(&calls));
    let dir = tempfile::tempdir().unwrap();
    let (host, sense) = running(addr, dir.path());
    health(&host, "error", "could not return its messages");

    sense.handler().typing(TypingParams {
        meta: HostMeta {
            nonce: "n".into(),
            seq: 1,
        },
        transport: "imessage".into(),
        conversation_id: "iMessage;-;friend@example.test".into(),
        thread_id: None,
        state: TypingState::Start,
    });
    // The upkeep loop looks every 500 ms.
    std::thread::sleep(Duration::from_millis(1_300));
    let typing: Vec<String> = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.contains("/typing"))
        .cloned()
        .collect();
    assert!(!typing.is_empty(), "typing was never shown");
    assert!(
        !typing.iter().any(|c| c.starts_with("DELETE")),
        "{typing:?}"
    );
    sense.stop();
    stop.store(true, Ordering::SeqCst);
    thread.join().unwrap();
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
    assert!(sense.client().wait_connected(PATIENCE));
    let place = dir.path().join("catch-up.json");
    while !place.exists() {
        std::thread::sleep(Duration::from_millis(10));
    }
    rows.lock()
        .unwrap()
        .push(row(1, 1_000, "no webhook for this one"));
    let frame = host.next_method(method::INBOUND);
    assert!(format!("{frame:?}").contains("no webhook for this one"));
    sense.stop();
}

#[test]
fn a_three_minute_late_eventless_text_reaches_the_host_within_two_seconds() {
    let rows: Rows = Arc::default();
    rows.lock().unwrap().push(row(0, -300_000, "history"));
    let bb = QueryServer::new(&rows, true);
    let (host, connector) = MockHost::new("tok", Limits::default(), true);
    let dir = tempfile::tempdir().unwrap();
    let sent = ouro_sense_sdk::now_ms() - 180_000;
    std::fs::write(
        dir.path().join("catch-up.json"),
        json!({"next_row":1, "since_ms":sent-1}).to_string(),
    )
    .unwrap();
    let cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{}", bb.addr),
        "bb-pass",
        "s",
        dir.path().to_path_buf(),
    );
    let sense = IMessageSense::start(cfg, "tok", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    // Allow the old 10 s default its first empty pass, so only post-insertion delay is measured.
    let ready_by = Instant::now() + Duration::from_secs(15);
    while bb.requests.load(Ordering::SeqCst) < 4 && Instant::now() < ready_by {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        bb.requests.load(Ordering::SeqCst) >= 4,
        "initial pass did not finish"
    );
    let mut late = row(1, 0, "synthetic late text");
    late["dateCreated"] = json!(ouro_sense_sdk::now_ms() - 180_000);
    let inserted = {
        let mut rows = rows.lock().unwrap();
        let inserted = Instant::now();
        rows.push(late);
        inserted
    };
    // #5198's acceptance budget starts at insertion, not at the message's sent time.
    let budget = Duration::from_secs(2);
    let frame = host.recv_method(method::INBOUND, budget);
    let elapsed = inserted.elapsed();
    sense.stop();
    assert!(
        elapsed <= budget,
        "insertion-to-host delay was {elapsed:?}; received {frame:?}"
    );
    let Some(Frame::Request { params, .. }) = frame else {
        panic!("no inbound frame within {budget:?}");
    };
    assert_eq!(params["idempotency_key"], "bb:msg:guid-1");
    assert_eq!(params["content_blocks"][0]["text"], "synthetic late text");
    eprintln!("synthetic eventless text: insertion-to-host {elapsed:?}, sent 180 s earlier");
}

#[test]
fn a_row_keeps_its_confirmation_wait_until_its_text_is_present() {
    for age in [0, 180_000] {
        let rows: Rows = Arc::default();
        let bb = QueryServer::new(&rows, true);
        let host = Arc::new(Host::default());
        let dir = tempfile::tempdir().unwrap();
        let now = ouro_sense_sdk::now_ms();
        let mut late = row(1, 0, "");
        late["dateCreated"] = json!(now - age);
        rows.lock().unwrap().push(late.clone());
        std::fs::write(
            dir.path().join("catch-up.json"),
            json!({"next_row":1, "since_ms":now-180_001}).to_string(),
        )
        .unwrap();
        let interval = IMessageConfig::new(
            "127.0.0.1:0",
            &format!("http://{}", bb.addr),
            "bb-pass",
            "s",
            dir.path().to_path_buf(),
        )
        .catch_up_every;
        let mut rig = sense(bb.addr, &host, dir.path());
        let mut elapsed = Duration::ZERO;
        // The row finishes 750 ms after discovery, within the pre-existing 1 s confirmation wait.
        while elapsed < Duration::from_secs(2) && host.texts().is_empty() {
            if elapsed >= Duration::from_millis(750) {
                late["text"] = json!("synthetic completed text");
                rows.lock().unwrap()[0] = late.clone();
            }
            let delay = rig
                .catch_up
                .poll(now + elapsed.as_millis() as u64, interval, false);
            assert!(!delay.is_zero());
            elapsed += delay;
        }
        assert_eq!(host.texts(), ["synthetic completed text"]);
        assert_eq!(rig.post(&late), 200);
        rig.pass();
        rig.pass();
        assert_eq!(host.texts(), ["synthetic completed text"]);
    }
}

#[test]
fn late_rows_keep_being_discovered_while_another_row_is_settling() {
    let rows: Rows = Arc::default();
    let bb = QueryServer::new(&rows, true);
    let host = Arc::new(Host::default());
    let dir = tempfile::tempdir().unwrap();
    let now = ouro_sense_sdk::now_ms();
    let mut first = row(1, 0, "first synthetic text");
    first["dateCreated"] = json!(now - 180_000);
    rows.lock().unwrap().push(first);
    std::fs::write(
        dir.path().join("catch-up.json"),
        json!({"next_row":1, "since_ms":now-180_001}).to_string(),
    )
    .unwrap();
    let interval = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{}", bb.addr),
        "bb-pass",
        "s",
        dir.path().to_path_buf(),
    )
    .catch_up_every;
    let mut rig = sense(bb.addr, &host, dir.path());
    let mut delay = rig.catch_up.poll(now, interval, false);
    let mut second = row(2, 0, "second synthetic text");
    second["dateCreated"] = json!(now - 180_000);
    rows.lock().unwrap().push(second);
    // #5198: insert 1 ms after a scan; allow 10 ms of work per scan, not a pressure test.
    let inserted_at = 1;
    let mut elapsed = 0;
    while elapsed < 2_000 && host.texts().len() < 2 {
        elapsed += delay.as_millis() as u64 + 10;
        delay = rig.catch_up.poll(now + elapsed, interval, false);
    }
    assert_eq!(
        host.texts(),
        ["first synthetic text", "second synthetic text"]
    );
    assert!(
        elapsed - inserted_at < 2_000,
        "insertion-to-host: {} ms",
        elapsed - inserted_at
    );
}
