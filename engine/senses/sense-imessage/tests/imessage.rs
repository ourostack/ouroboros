use ouro_sense_sdk::testing::{MockHost, PATIENCE};
use ouro_sense_sdk::{
    Frame, Limits, NullSink, OutboundKind, OutboundParams, ReactionParams, code, method,
};
use sense_imessage::{IMessageConfig, IMessageSense, SendHealth};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

type PostEvent = (&'static str, &'static str);

#[path = "../../paused-tests.rs"]
mod paused_tests;
#[path = "../../reset-tests.rs"]
mod reset_tests;

#[test]
fn a_paused_agent_still_answers_on_imessage() {
    let mut ids = 1..;
    let (bb, calls, _) = mock_with(move |path, _| {
        (path == "/api/v1/message/text").then(|| {
            let guid = format!("bb-sent-{}", ids.next().unwrap());
            json!({"status": 200, "data": {"guid": guid}})
        })
    })
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (chat, person) = ("iMessage;-;+15550199", "+15550199");
    let host = paused_tests::host(dir.path(), "imessage", "imessage", person);
    let cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb}"),
        "password",
        "hook",
        dir.path().join("staging"),
    );
    let sense = IMessageSense::start(
        cfg,
        paused_tests::TOKEN,
        Arc::new(paused_tests::connector(&host)),
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(paused_tests::WAIT));
    let url = format!("http://{}/webhook", sense.local_addr().unwrap());
    let say = |id: &str, text: &str| {
        let body = json!({"type": "new-message", "data": {
            "guid": id, "isFromMe": false, "chatGuid": chat, "handle": {"address": person},
            "text": text, "dateCreated": ouro_sense_sdk::now_ms()}});
        ureq::post(&url)
            .set("X-BlueBubbles-Secret", "hook")
            .send_string(&body.to_string())
            .unwrap();
    };
    let sent = || format!("{:?}", calls.lock().unwrap());
    paused_tests::check(&host, "imessage", chat, say, sent);
    sense.stop();
    host.shutdown();
}

#[test]
fn resets_leave_imessage_answering() {
    reset_tests::check_resets("imessage::reset_fixture");
}

#[test]
#[ignore = "runs in a subprocess with the fatal panic hook"]
fn reset_fixture() {
    ouro_sense_sdk::version_asked("sense-imessage", env!("OURO_BUILD_COMMIT"));
    let (bb_addr, _, _) = start_mock_bb().unwrap();
    let (_host, connector) = MockHost::new("reset-test", Limits::default(), true);
    let staging = tempfile::tempdir().unwrap();
    let cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb_addr}"),
        "password",
        "secret",
        staging.path().to_path_buf(),
    );
    let sense =
        IMessageSense::start(cfg, "reset-test", Arc::new(connector), Arc::new(NullSink)).unwrap();
    reset_tests::fixture_ready(sense.local_addr().unwrap());
    sense.stop();
}

struct Watch {
    events: mpsc::Sender<PostEvent>,
    scripted_guid: Option<String>,
}

// Each fixture submits one request at a time. Capture its channel at POST arrival, so even
// a delayed respond() that finishes during the next send reports only to the original one.
#[derive(Clone, Default)]
struct Posts(Arc<Mutex<Option<Watch>>>);

impl Posts {
    fn watch(&self, scripted_key: Option<&str>) -> mpsc::Receiver<PostEvent> {
        let (tx, events) = mpsc::channel();
        *self.0.lock().unwrap() = Some(Watch {
            events: tx,
            scripted_guid: scripted_key.map(|key| format!("ouro:{key}:0")),
        });
        events
    }

    fn received(
        &self,
        req: &tiny_http::Request,
        scripted_body: Option<&str>,
    ) -> impl FnOnce(std::io::Result<()>) + use<> {
        let path = req.url().split('?').next().unwrap_or_default();
        let kind = match (req.method(), path) {
            (tiny_http::Method::Post, "/api/v1/message/text") => Some("text"),
            (tiny_http::Method::Post, "/api/v1/message/attachment") => Some("attachment"),
            (tiny_http::Method::Post, "/api/v1/message/react") => Some("reaction"),
            (tiny_http::Method::Post, p)
                if p.starts_with("/api/v1/message/") && p.ends_with("/edit") =>
            {
                Some("edit")
            }
            _ => None,
        };
        // The scripted timeout test can also start its next send before the previous POST
        // even arrives. Only count its single text part, never log the correlation key.
        #[derive(serde::Deserialize)]
        struct Text<'a> {
            #[serde(rename = "tempGuid")]
            guid: &'a str,
        }
        let posted = scripted_body.and_then(|body| serde_json::from_str::<Text>(body).ok());
        let sender = kind.and_then(|kind| {
            let active = self.0.lock().unwrap();
            let watch = active.as_ref()?;
            if let Some(expected) = &watch.scripted_guid
                && posted?.guid != expected
            {
                return None;
            }
            Some((watch.events.clone(), kind))
        });
        let record = move |stage| {
            if let Some((events, kind)) = &sender {
                let _ = events.send((kind, stage));
            }
        };
        record("received");
        // tiny_http can return Ok even if the peer closed. This isn't evidence of a read.
        move |result| match result {
            Ok(()) => record("respond Ok"),
            Err(_) => record("respond Err"),
        }
    }

    fn push<'a>(
        &self,
        host: &'a MockHost,
        sense: &'a IMessageSense,
        id: u64,
        name: &str,
        params: &impl serde::Serialize,
        scripted_key: Option<&str>,
    ) -> Attempt<'a> {
        let events = self.watch(scripted_key);
        let before = (name == method::OUTBOUND).then(|| dispatched(sense));
        assert!(
            host.push(name, params, Some(id)),
            "request {id}: host.push failed; host connected now={}",
            host.is_connected()
        );
        Attempt {
            host,
            sense,
            id,
            before,
            events,
            started: Instant::now(),
        }
    }
}

// The SDK bumps this counter just before calling the handler, releasing the counter lock
// first.
fn dispatched(sense: &IMessageSense) -> u64 {
    sense
        .client()
        .counters()
        .get("outbound")
        .copied()
        .unwrap_or(0)
}

struct Attempt<'a> {
    host: &'a MockHost,
    sense: &'a IMessageSense,
    id: u64,
    before: Option<u64>,
    events: mpsc::Receiver<PostEvent>,
    started: Instant,
}

impl Attempt<'_> {
    fn missing(self) -> String {
        let (dispatch, posts) = send_progress(&self.events, self.before, || dispatched(self.sense));
        format!(
            "no response read for request {} after {:?} (timeout {PATIENCE:?} or channel closed); \
             host connected at submission, push OK, connected now={}; SDK dispatch: {dispatch}; stand-in POSTs: {posts}",
            self.id,
            self.started.elapsed(),
            self.host.is_connected(),
        )
    }

    fn next(self) -> Frame {
        self.host
            .next()
            .unwrap_or_else(|| panic!("{}", self.missing()))
    }
}

fn send_progress(
    events: &mpsc::Receiver<PostEvent>,
    before: Option<u64>,
    sample: impl FnOnce() -> u64,
) -> (&'static str, String) {
    // Dispatch precedes the POST. Sample its monotonic counter last so a late send
    // cannot show a POST alongside an earlier "not observed" dispatch.
    let posts = observed_posts(events);
    let dispatch = match before {
        Some(n) if sample() > n => "observed",
        Some(_) => "not observed",
        None => "not counted",
    };
    (dispatch, posts)
}

fn observed_posts(events: &mpsc::Receiver<PostEvent>) -> String {
    let mut posts = events
        .try_iter()
        .map(|(kind, stage)| format!("{kind} {stage}"))
        .collect::<Vec<_>>();
    if posts.is_empty() {
        posts.push("none observed".into());
    }
    posts.join(", ")
}

#[test]
fn a_post_cannot_appear_ahead_of_its_dispatch() {
    let (tx, events) = mpsc::channel();
    let mut count = 1;
    let before = Some(count);
    let progress = send_progress(&events, before, || {
        // The send races the snapshot immediately after the counter read.
        let sampled = count;
        count += 1;
        tx.send(("text", "received")).unwrap();
        sampled
    });
    assert_eq!(progress, ("not observed", "none observed".into()));
    assert_eq!(
        send_progress(&events, before, || count),
        ("observed", "text received".into())
    );
}

#[test]
fn a_late_post_or_reply_cannot_describe_the_next_send() {
    let posts = Posts::default();
    let req = tiny_http::TestRequest::new()
        .with_method(tiny_http::Method::Post)
        .with_path("/api/v1/message/text?password=private")
        .into();
    let body = Some(r#"{"tempGuid":"ouro:first:0","message":"private"}"#);
    let first = posts.watch(Some("first"));
    let delayed = posts.received(&req, body);
    let second = posts.watch(Some("second"));
    delayed(Ok(()));
    posts.received(&req, body)(Ok(()));
    assert_eq!(observed_posts(&first), "text received, text respond Ok");
    assert_eq!(observed_posts(&second), "none observed");
    let reply = posts.received(&req, Some(r#"{"tempGuid":"ouro:second:0"}"#));
    reply(Err(std::io::Error::other("private")));
    assert_eq!(observed_posts(&second), "text received, text respond Err");
}

type CallLog = Arc<Mutex<Vec<(String, Value)>>>;

fn start_mock_bb() -> std::io::Result<(std::net::SocketAddr, CallLog, Posts)> {
    mock_with(|_, _| None)
}

fn mock_with(
    mut answer: impl FnMut(&str, &Value) -> Option<Value> + Send + 'static,
) -> std::io::Result<(std::net::SocketAddr, CallLog, Posts)> {
    let server = tiny_http::Server::http("127.0.0.1:0").map_err(std::io::Error::other)?;
    let addr = server
        .server_addr()
        .to_ip()
        .ok_or_else(|| std::io::Error::other("no ip"))?;
    let seen: CallLog = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen);
    let posts = Posts::default();
    let probe = posts.clone();
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let responded = probe.received(&req, None);
            let url = req.url().to_string();
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            let mut parsed = serde_json::from_str::<Value>(&body).unwrap_or(Value::Null);
            if url.starts_with("/api/v1/message/attachment") {
                let target = body
                    .split("name=\"selectedMessageGuid\"\r\n\r\n")
                    .nth(1)
                    .and_then(|s| s.lines().next());
                parsed = json!({"selectedMessageGuid": target});
            }
            let path = url.split('?').next().unwrap();
            let reply = if let Some(reply) = answer(path, &parsed) {
                reply
            } else if url.starts_with("/api/v1/message/query") {
                let chat = &parsed["chatGuid"];
                if chat.is_string() {
                    assert_eq!(parsed["where"][0]["statement"], "message.guid LIKE :prefix");
                    assert_eq!(parsed["with"], json!(["chat"]));
                }
                let prefix = parsed["where"][0]["args"]["prefix"]
                    .as_str()
                    .and_then(|p| p.strip_suffix('%'));
                let mut rows = Vec::new();
                for (row, (room, id)) in [
                    ("iMessage;-;+15550199", "msg-in-1"),
                    ("orchard", "BLUEBIRD-one"),
                    ("orchard", "green-two"),
                    ("orchard", "green-three"),
                    ("orchard", "green-two-more"),
                    ("meadow", "BLUEBIRD-elsewhere"),
                    ("meadow", "green-elsewhere"),
                    ("partial", "BLUEBIRD-first"),
                ]
                .iter()
                .enumerate()
                {
                    // A misbehaving service also returns another chat's matching IDs.
                    if (chat == room || *room == "meadow")
                        && prefix.is_some_and(|p| id.to_lowercase().starts_with(&p.to_lowercase()))
                    {
                        rows.push(
                            json!({"originalROWID": row+1, "guid": id, "chats":[{"guid":room}]}),
                        );
                    }
                }
                let total = if chat == "partial" {
                    rows.len() + 1
                } else {
                    rows.len()
                };
                json!({"status":200, "data":rows, "metadata":{
                    "limit":parsed["limit"], "offset":0, "total":total, "count":rows.len()
                }})
            } else if url.starts_with("/api/v1/message/attachment") {
                json!({"status": 200, "data": {"guid": "bb-file-1"}})
            } else if url.starts_with("/api/v1/message/text") && parsed["chatGuid"] == "meadow" {
                json!({"status": 504, "message": "Timeout waiting for the caption"})
            } else if url.starts_with("/api/v1/server/info") {
                json!({"status":200, "data":{"helper_connected":true}})
            } else if url.starts_with("/api/v1/message/text") {
                json!({"status": 200, "data": {"guid": "bb-sent-1"}})
            } else if url.starts_with("/api/v1/message/react") {
                json!({"status": 200, "data": {"guid": "bb-react-1"}})
            } else {
                json!({"status": 200})
            };
            seen_clone
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((url, parsed));
            responded(req.respond(tiny_http::Response::from_string(reply.to_string())));
        }
    });
    Ok((addr, seen, posts))
}

fn target_page(ask: &Value, rows: Vec<Value>) -> Value {
    json!({"status":200, "data":rows, "metadata":{
        "limit":ask["limit"], "offset":0, "total":rows.len(), "count":rows.len()
    }})
}

fn garden_reply(key: &str, file: Option<&std::path::Path>) -> OutboundParams {
    let mut out = stream_frame(OutboundKind::Message, key, "The plan");
    out.stream_id = None;
    out.conversation_id = "orchard".into();
    out.in_reply_to = Some("bluebird".into());
    if let Some(path) = file {
        out.attachments.push(ouro_sense_sdk::AttachmentRef {
            handle: "note".into(),
            name: Some("note.txt".into()),
            mime: "text/plain".into(),
            path: Some(path.to_string_lossy().into()),
            bytes: 4,
        });
    }
    out
}

#[test]
fn contradictory_chat_membership_never_makes_a_prefix_unique() {
    use ouro_sense_sdk::SenseHandler;
    for (top, linked) in [("orchard", "meadow"), ("meadow", "orchard")] {
        let (addr, calls, _) = mock_with(move |path, ask| {
            (path == "/api/v1/message/query").then(|| target_page(ask, vec![
                json!({"originalROWID":1,"guid":"bluebird-one","chats":[{"guid":"orchard"}]}),
                json!({"originalROWID":2,"guid":"bluebird-private","chatGuid":top,"chats":[{"guid":linked}]}),
            ]))
        }).unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        let error = stream_handler(addr)
            .unwrap()
            .outbound(garden_reply("conflict", Some(file.path())))
            .unwrap_err();
        assert_eq!(error.code, code::TERMINAL);
        assert!(error.message.contains("Nothing was sent") && !error.message.contains("private"));
        assert_eq!(calls.lock().unwrap().len(), 1, "only the lookup");
        eprintln!("Conflicting membership: {}", error.message);
    }
}

#[test]
fn an_unrecognized_chat_alias_needs_a_fresh_address_not_a_suffix_guess() {
    use ouro_sense_sdk::SenseHandler;
    let (addr, calls, _) = mock_with(|path, ask| {
        (path == "/api/v1/message/query").then(|| target_page(ask, vec![
            json!({"originalROWID":1,"guid":"bluebird-private","chats":[{"guid":"any;-;orchard"}]}),
        ]))
    })
    .unwrap();
    let mut p = garden_reply("alias", None);
    p.conversation_id = "SMS;-;orchard".into();
    let sense = stream_handler(addr).unwrap();
    let error = sense.outbound(p.clone()).unwrap_err();
    assert!(error.message.contains("conversation_id") && !error.message.contains("private"));
    assert_eq!(calls.lock().unwrap().len(), 1);
    eprintln!("Different chat address: {}", error.message);
    // The other name of that same chat is no guess.
    p.conversation_id = "iMessage;-;orchard".into();
    sense.outbound(p).unwrap();
}

#[test]
fn malformed_target_envelopes_do_not_break_the_next_call_on_the_same_sense() {
    let mut replies = [
        json!([]),
        json!(7),
        json!("bad"),
        json!({"status":200,"data":{}}),
    ]
    .into_iter();
    let (addr, calls, _) = mock_with(move |path, _| {
        if path == "/api/v1/message/query" {
            replies.next()
        } else {
            None
        }
    })
    .unwrap();
    let (host, connector) = MockHost::new("bad-page", Limits::default(), true);
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{addr}"),
        "test",
        "hook",
        dir.path().into(),
    );
    // The calls are counted, so none may come from the catch-up.
    cfg.catch_up_every = Duration::from_secs(3600);
    let sense =
        IMessageSense::start(cfg, "bad-page", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    for id in 1..=5 {
        let mut p = garden_reply(&format!("page-{id}"), None);
        p.meta = host.meta();
        assert!(host.push(method::OUTBOUND, &p, Some(id)));
        let result = host
            .next_response(id)
            .expect("the same connection must answer");
        if id < 5 {
            let error = result.unwrap_err();
            assert!(error.message.contains("Nothing was sent"));
            assert_eq!(error.data.unwrap()["not_sent"], true);
            assert_eq!(calls.lock().unwrap().len(), id as usize);
        } else {
            assert_eq!(result.unwrap()["external_message_id"], "bb-sent-1");
        }
    }
    eprintln!("Four malformed replies refused; next valid reply accepted on the same connection.");
    sense.stop();
}

fn posted_texts(calls: &CallLog) -> Vec<Value> {
    let calls = calls.lock().unwrap();
    calls
        .iter()
        .filter(|(url, _)| url.starts_with("/api/v1/message/text?"))
        .map(|(_, body)| body["selectedMessageGuid"].clone())
        .collect()
}

#[test]
fn a_reply_whose_first_lookup_takes_three_seconds_still_goes_out_once_in_its_thread() {
    use ouro_sense_sdk::SenseHandler;
    use sense_imessage::{BlueBubblesApi, BlueBubblesConfig, IMessageHandler, OutboundConfig};
    let mut first = true;
    let (addr, calls, _) = mock_with(move |path, _| {
        if path == "/api/v1/message/query" && std::mem::take(&mut first) {
            std::thread::sleep(Duration::from_secs(3));
        }
        None
    })
    .unwrap();
    let api = BlueBubblesApi::new(BlueBubblesConfig {
        base_url: format!("http://{addr}"),
        password: "pass".into(),
        allow_loopback_http: true,
        timeout: sense_imessage::DEFAULT_REQUEST_TIMEOUT,
    })
    .unwrap();
    let handler = IMessageHandler::new(
        Arc::new(api),
        OutboundConfig {
            verdict_wait: Duration::ZERO,
            ..OutboundConfig::default()
        },
        Arc::new(NullSink),
        Arc::new(sense_imessage::ShutdownSignal::default()),
    );
    let sent = handler.outbound(garden_reply("slow-look", None)).unwrap();
    assert_eq!(sent.external_message_id, "bb-sent-1");
    assert_eq!(posted_texts(&calls), ["BLUEBIRD-one"]);
}

#[test]
fn a_reply_whose_lookups_all_fail_says_so_and_goes_out_once_when_asked_again() {
    use ouro_sense_sdk::SenseHandler;
    let down = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let stalled = Arc::clone(&down);
    let (addr, calls, _) = mock_with(move |path, _| {
        (path == "/api/v1/message/query" && stalled.load(std::sync::atomic::Ordering::SeqCst))
            .then(|| json!({"status":504,"message":"Gateway timeout"}))
    })
    .unwrap();
    let handler = stream_handler(addr).unwrap();
    let p = garden_reply("stalled", None);
    let unsent = |error: ouro_sense_sdk::RpcError| {
        assert_eq!(error.code, code::RETRYABLE);
        assert_eq!(
            error.data,
            Some(json!({"nothing_sent": true, "target_not_looked_up": true}))
        );
        assert!(error.message.contains("Nothing was sent"));
        assert!(!error.message.contains("conversation_id"), "{error:?}");
    };
    unsent(handler.outbound(p.clone()).unwrap_err());
    unsent(handler.recover_outbound(p.clone()).unwrap_err());
    let looked = calls.lock().unwrap().len();
    unsent(handler.outbound_receipt(p.clone()).unwrap_err());
    assert_eq!(
        calls.lock().unwrap().len(),
        looked,
        "a check looks nothing up"
    );
    assert!(posted_texts(&calls).is_empty());

    down.store(false, std::sync::atomic::Ordering::SeqCst);
    let sent = handler.recover_outbound(p.clone()).unwrap();
    assert_eq!(handler.recover_outbound(p).unwrap(), sent);
    assert_eq!(posted_texts(&calls), ["BLUEBIRD-one"]);

    let error = handler
        .recover_outbound(garden_reply("never-seen", None))
        .unwrap_err();
    assert_eq!(error.code, code::UNCONFIRMED, "no record proves nothing");
}

#[test]
fn a_message_id_that_is_not_in_the_chat_is_refused_after_one_lookup() {
    use ouro_sense_sdk::SenseHandler;
    let (addr, calls, _) = start_mock_bb().unwrap();
    let mut p = garden_reply("missing", None);
    p.in_reply_to = Some("missing".into());
    let error = stream_handler(addr).unwrap().outbound(p).unwrap_err();
    assert_eq!(error.code, code::TERMINAL);
    assert!(error.message.contains("No message in this chat"));
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[test]
fn an_explicit_crash_after_upload_keeps_the_file_and_stops_recovery_on_target_drift() {
    use ouro_sense_sdk::SenseHandler;
    let mut lookups = 0;
    let (addr, calls, _) = mock_with(move |path, ask| match path {
        "/api/v1/message/query" => {
            lookups += 1;
            let first =
                json!({"originalROWID":1,"guid":"bluebird-one","chats":[{"guid":"orchard"}]});
            let other =
                json!({"originalROWID":2,"guid":"bluebird-two","chats":[{"guid":"orchard"}]});
            Some(target_page(
                ask,
                match lookups {
                    1 => vec![first],
                    2 => vec![other],
                    _ => vec![first, other],
                },
            ))
        }
        "/api/v1/message/text" => {
            Some(json!({"status":500,"error":{"message":"Messages crashed"}}))
        }
        _ => None,
    })
    .unwrap();
    let handler = stream_handler(addr).unwrap();
    let file = tempfile::NamedTempFile::new().unwrap();
    let p = garden_reply("interrupted", Some(file.path()));
    let error = handler.outbound(p.clone()).unwrap_err();
    eprintln!("After accepted file: {}", error.message);
    assert_eq!(error.code, code::UNCONFIRMED);
    // The file went out, so the caller must not hear that nothing did.
    assert_eq!(error.data, Some(json!({"partial": true})));
    for detail in [
        "Accepted: file 1",
        "Messages crashed",
        "Delivery is unknown",
    ] {
        assert!(error.message.contains(detail));
    }
    for reason in ["changed", "verify"] {
        let error = handler.recover_outbound(p.clone()).unwrap_err();
        eprintln!("Recovery: {}", error.message);
        assert_eq!(error.code, code::UNCONFIRMED);
        assert!(error.message.contains(reason) && !error.message.contains("Nothing was sent"));
    }
    let calls = calls.lock().unwrap();
    let posts: Vec<_> = calls
        .iter()
        .map(|(url, _)| url.split('?').next().unwrap())
        .filter(|path| *path != "/api/v1/message/query")
        .collect();
    assert_eq!(
        posts,
        ["/api/v1/message/attachment", "/api/v1/message/text"]
    );
}

#[test]
fn the_file_and_slow_caption_share_one_host_wait_including_the_status_check() {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let (host, connector) = MockHost::new("slow-caption", Limits::default(), true);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("note.txt");
    std::fs::write(&file, "note").unwrap();
    let mut cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{addr}"),
        "test",
        "hook",
        dir.path().into(),
    );
    cfg.catch_up_every = Duration::from_secs(60);
    let sense =
        IMessageSense::start(cfg, "slow-caption", Arc::new(connector), Arc::new(NullSink)).unwrap();
    let wait = sense_imessage::DEFAULT_REQUEST_TIMEOUT;
    assert!(sense.client().wait_connected(wait));
    let mut p = garden_reply("slow", Some(&file));
    p.meta = host.meta();
    let started = Instant::now();
    assert!(host.push(method::OUTBOUND, &p, Some(1)));
    let receive = |kind: &str| loop {
        let mut request = server.recv_timeout(wait).unwrap().expect("request");
        let path = request.url().split('?').next().unwrap();
        if path == "/api/v1/icloud/account" {
            request
                .respond(tiny_http::Response::from_string(
                    r#"{"status":200,"data":{}}"#,
                ))
                .unwrap();
            continue;
        }
        assert!(
            request.url().starts_with(kind),
            "expected {kind}, got {path}"
        );
        let mut body = String::new();
        request.as_reader().read_to_string(&mut body).unwrap();
        break (request, body);
    };
    let (lookup, body) = receive("/api/v1/message/query?");
    let page = target_page(
        &serde_json::from_str(&body).unwrap(),
        vec![json!({"originalROWID":1,"guid":"bluebird-one","chats":[{"guid":"orchard"}]})],
    );
    std::thread::sleep(Duration::from_millis(300));
    lookup
        .respond(tiny_http::Response::from_string(page.to_string()))
        .unwrap();
    let (upload, _) = receive("/api/v1/message/attachment?");
    std::thread::sleep(Duration::from_secs(5));
    upload
        .respond(tiny_http::Response::from_string(
            json!({"status":200,"data":{"guid":"file-one"}}).to_string(),
        ))
        .unwrap();
    let (_held, _) = receive("/api/v1/message/text?");
    let (status, _) = receive("/api/v1/server/info?");
    std::thread::sleep(Duration::from_millis(300));
    status
        .respond(tiny_http::Response::from_string(
            json!({"status":200,"data":{"helper_connected":false}}).to_string(),
        ))
        .unwrap();
    let error = host.recv_response(1, wait).unwrap().unwrap_err();
    let elapsed = started.elapsed();
    eprintln!("After {elapsed:?} of {wait:?}: {}", error.message);
    assert!(
        elapsed + Duration::from_secs(1) < wait,
        "no margin for the host response"
    );
    assert_eq!(error.code, code::UNCONFIRMED);
    for part in [
        "Accepted: file 1",
        "Delivery is unknown",
        "helper is disconnected",
    ] {
        assert!(error.message.contains(part));
    }
    assert!(server.try_recv().unwrap().is_none());
    sense.stop();
}

#[test]
fn an_unknown_stream_overflow_is_not_reposted_on_tick_flush_or_replay() {
    use ouro_sense_sdk::SenseHandler;
    let (addr, calls, _) = mock_with(|path, body| {
        (path == "/api/v1/message/text"
            && body["tempGuid"]
                .as_str()
                .unwrap()
                .starts_with("ouro:overflow:"))
        .then(|| json!({"status":504}))
    })
    .unwrap();
    let h = stream_handler(addr).unwrap();
    let mut start = garden_reply("start", None);
    start.kind = OutboundKind::StreamStart;
    start.stream_id = Some("stream".into());
    h.outbound(start.clone()).unwrap();
    let mut end = start;
    end.kind = OutboundKind::StreamFinal;
    end.idempotency_key = "end".into();
    end.text = "The plan. ".repeat(240);
    assert_eq!(h.outbound(end.clone()).unwrap_err().code, code::UNCONFIRMED);
    h.tick(ouro_sense_sdk::now_ms() + 5000);
    h.flush_all();
    assert_eq!(h.outbound(end.clone()).unwrap_err().code, code::UNCONFIRMED);
    h.tick(u64::MAX);
    assert_eq!(h.outbound(end).unwrap_err().code, code::UNCONFIRMED);
    let posts = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(url, _)| url.starts_with("/api/v1/message/text?"))
        .count();
    assert_eq!(posts, 2, "one start and exactly one overflow post");
}

#[test]
fn a_stream_file_follows_the_start_and_cannot_change_its_target() {
    use ouro_sense_sdk::SenseHandler;
    let (addr, calls, _) = start_mock_bb().unwrap();
    let h = stream_handler(addr).unwrap();
    let mut start = garden_reply("start", None);
    start.kind = OutboundKind::StreamStart;
    start.stream_id = Some("stream".into());
    h.outbound(start.clone()).unwrap();
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut end = garden_reply("end", Some(file.path()));
    end.kind = OutboundKind::StreamFinal;
    end.stream_id = start.stream_id;
    end.in_reply_to = Some("green-two".into());
    assert_eq!(h.outbound(end.clone()).unwrap_err().code, code::UNCONFIRMED);
    end.in_reply_to = None;
    h.outbound(end).unwrap();
    let calls = calls.lock().unwrap();
    let files: Vec<_> = calls
        .iter()
        .filter(|(url, _)| url.starts_with("/api/v1/message/attachment?"))
        .collect();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].1["selectedMessageGuid"], "BLUEBIRD-one");
}

#[test]
fn reply_targets_are_checked_before_the_first_file_text_or_tapback() {
    let (addr, calls, _) = start_mock_bb().unwrap();
    let (host, connector) = MockHost::new("reply-test", Limits::default(), true);
    let staging = tempfile::tempdir().unwrap();
    let file = staging.path().join("note.txt");
    std::fs::write(&file, "note").unwrap();
    let cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{addr}"),
        "test",
        "test-hook",
        staging.path().into(),
    );
    let sense =
        IMessageSense::start(cfg, "reply-test", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    let send = |id, chat: &str, target: &str, with_file| {
        let mut out = stream_frame(OutboundKind::Message, &format!("send-{id}"), "See the note");
        out.meta = host.meta();
        out.stream_id = None;
        out.conversation_id = chat.into();
        out.in_reply_to = Some(target.into());
        if with_file {
            out.attachments.push(ouro_sense_sdk::AttachmentRef {
                handle: "note".into(),
                name: Some("note.txt".into()),
                mime: "text/plain".into(),
                path: Some(file.to_string_lossy().into()),
                bytes: 4,
            });
        }
        assert!(host.push(method::OUTBOUND, &out, Some(id)));
        host.next_response(id).expect("send response")
    };
    let react = |id, target: &str| {
        let p = ReactionParams {
            meta: host.meta(),
            idempotency_key: format!("react-{id}"),
            transport: "imessage".into(),
            conversation_id: "orchard".into(),
            target_external_id: target.into(),
            name: "heart".into(),
        };
        assert!(host.push(method::REACTION, &p, Some(id)));
        host.next_response(id).expect("reaction response")
    };
    let sent = || {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(url, body)| {
                let kind = url.split('?').next()?.strip_prefix("/api/v1/message/")?;
                matches!(kind, "text" | "attachment" | "react")
                    .then(|| (kind.to_string(), body["selectedMessageGuid"].clone()))
            })
            .collect::<Vec<_>>()
    };
    for (error, reason) in [
        (send(1, "orchard", "green", true), "several"),
        (send(2, "orchard", "green-elsewhere", false), "No message"),
        (react(3, "green"), "several"),
        (react(4, "missing"), "No message"),
        (send(5, "partial", "bluebird", true), "verify"),
        (send(6, "orchard", " ", false), "full"),
        (send(9, "orchard", "g%", false), "without wildcards"),
        (react(10, "g_"), "without wildcards"),
    ] {
        let error = error.unwrap_err();
        eprintln!("{} Send requests: {}", error.message, sent().len());
        assert_eq!(error.code, code::TERMINAL);
        assert_eq!(error.data.unwrap()["not_sent"], true);
        assert!(error.message.contains("Nothing was sent") && error.message.contains(reason));
        assert!(!error.message.contains("elsewhere"));
        if reason == "several" {
            assert!(error.message.contains("green-two") && error.message.contains("green-three"));
        }
    }
    assert!(sent().is_empty());
    let receipt = send(7, "orchard", "bluebird", true).unwrap();
    assert_eq!(receipt["other_message_ids"], json!(["bb-file-1"]));
    assert_eq!(receipt["external_message_id"], "bb-sent-1");
    assert_eq!(send(7, "orchard", "bluebird", true).unwrap(), receipt);
    react(8, "bluebird").unwrap();
    eprintln!("Confirmed reply and tapback: {:?}", sent());
    assert_eq!(
        sent(),
        ["attachment", "text", "react"].map(|kind| (kind.into(), json!("BLUEBIRD-one")))
    );
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, body)| body["chatGuid"] == "orchard"
                && body["where"][0]["args"]["prefix"] == "bluebird%")
            .count(),
        2
    );
    react(11, "green-two").unwrap();
    assert_eq!(
        sent().last().unwrap().1,
        "green-two",
        "an exact ID wins over a longer prefix match"
    );
    let caption = send(12, "meadow", "bluebird", true).unwrap_err();
    eprintln!("Caption after upload: {}", caption.message);
    assert_eq!(caption.code, code::UNCONFIRMED);
    assert!(caption.message.contains("Accepted: file 1"));
    assert!(caption.message.contains("Delivery is unknown"));
    assert!(
        !caption.message.contains("disconnected") && !caption.message.contains("Nothing was sent")
    );
    assert_eq!(sent().len(), 6, "neither part was sent twice");
    sense.stop();
}

#[test]
fn direct_attachment_text_and_channel_reaction_cannot_skip_target_validation() {
    use ouro_sense_sdk::{ActionName, ActionRequest, SenseHandler};
    let (addr, calls, _) = start_mock_bb().unwrap();
    let api = sense_imessage::BlueBubblesApi::new(sense_imessage::BlueBubblesConfig {
        base_url: format!("http://{addr}"),
        password: "test".into(),
        allow_loopback_http: true,
        timeout: Duration::from_secs(3),
    })
    .unwrap();
    let file = tempfile::NamedTempFile::new().unwrap();
    let bubble = sense_imessage::Bubble {
        text: "note".into(),
        formatting: vec![],
    };
    let action = |target| {
        stream_handler(addr).unwrap().execute_action(&ActionRequest {
        meta: ouro_sense_sdk::HostMeta { nonce:"n".into(), seq:1 },
        request_id:"tap".into(), action:ActionName::ChannelReact, deadline:u64::MAX,
        args:json!({"conversation_id":"orchard","target_external_id":target,"name":"heart"}),
    })
    };
    assert!(
        api.send_text("orchard", &bubble, Some("green"), "text")
            .is_err()
    );
    let attach = |id| {
        api.send_attachment(
            "orchard",
            file.path(),
            "note.txt",
            "text/plain",
            Some(id),
            "file",
        )
    };
    assert!(attach("missing").is_err());
    assert!(
        action("green")
            .error
            .unwrap()
            .message
            .contains("Nothing was sent")
    );
    assert!(
        calls
            .lock()
            .unwrap()
            .iter()
            .all(|(url, _)| url.starts_with("/api/v1/message/query?"))
    );
    attach("bluebird").unwrap();
    assert_eq!(
        action("bluebird").result.unwrap()["message_guid"],
        "bb-react-1"
    );
    let calls = calls.lock().unwrap();
    let targets: Vec<_> = calls
        .iter()
        .filter_map(|(_, body)| body["selectedMessageGuid"].as_str())
        .collect();
    assert_eq!(targets, ["BLUEBIRD-one"; 2]);
}

#[test]
fn imessage_sense_roundtrip_webhook_auth_outbound_stream_and_reactions() {
    let (bb_addr, bb_calls, posts) = start_mock_bb().unwrap();
    let (host, connector) = MockHost::new("tok-bb", Limits::default(), true);
    let staging = tempfile::tempdir().unwrap();
    let mut cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb_addr}"),
        "bb-pass",
        "hook-secret",
        staging.path().to_path_buf(),
    );
    cfg.allow_loopback_http = true;
    cfg.catch_up_every = Duration::from_secs(3600);
    let sense =
        IMessageSense::start(cfg, "tok-bb", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    let listen = sense.local_addr().unwrap();

    // Unauthenticated webhook rejected with 401.
    let unauth = ureq::post(&format!("http://{listen}/webhook"))
        .set("X-BlueBubbles-Secret", "wrong")
        .send_string("{}");
    assert!(matches!(unauth, Err(ureq::Error::Status(401, _))));

    // Authenticated inbound message reaches MockHost.
    let payload = json!({
        "type": "new-message",
        "data": {
            "guid": "msg-in-1",
            "isFromMe": false,
            "chatGuid": "iMessage;-;+15550199",
            "handle": {"address": "+15550199"},
            "text": "hello from iMessage",
            "threadOriginatorGuid": "root-1"
        }
    });
    let ok = ureq::post(&format!("http://{listen}/webhook"))
        .set("X-BlueBubbles-Secret", "hook-secret")
        .send_string(&payload.to_string())
        .unwrap();
    assert_eq!(ok.status(), 200);

    let frame = host
        .next_method(method::INBOUND)
        .expect("inbound frame should reach host");
    let Frame::Request { params, .. } = frame else {
        panic!("expected request frame");
    };
    assert_eq!(params["transport"], "imessage");
    assert_eq!(params["conversation_id"], "iMessage;-;+15550199");
    assert_eq!(params["thread_id"], "root-1");
    assert_eq!(params["sender_external_id"], "+15550199");

    // BlueBubbles resends the message as `updated-message` once it is read or delivered: the
    // echo is the same message, so it never starts a second turn.
    let mut echo = payload.clone();
    echo["type"] = json!("updated-message");
    let echoed = ureq::post(&format!("http://{listen}/webhook"))
        .set("X-BlueBubbles-Secret", "hook-secret")
        .send_string(&echo.to_string())
        .unwrap();
    assert_eq!(echoed.into_string().unwrap(), "duplicate");

    // Outbound message, an inline reply the agent asked for, + reaction roundtrip to BlueBubbles.
    let out = OutboundParams {
        meta: host.meta(),
        idempotency_key: "out-1".into(),
        transport: "imessage".into(),
        conversation_id: "iMessage;-;+15550199".into(),
        thread_id: Some("root-1".into()),
        in_reply_to: Some("msg-in-1".into()),
        kind: OutboundKind::Message,
        stream_id: None,
        text: "Hello back!".into(),
        composed_ui: None,
        attachments: vec![],
    };
    let outbound = |id, out: &OutboundParams| {
        posts
            .push(&host, &sense, id, method::OUTBOUND, out, None)
            .next()
    };
    let resp = outbound(50, &out);
    assert!(matches!(
        resp,
        Frame::Response {
            id: 50,
            outcome: Ok(_)
        }
    ));

    let react = ReactionParams {
        meta: host.meta(),
        idempotency_key: "react-1".into(),
        transport: "imessage".into(),
        conversation_id: "iMessage;-;+15550199".into(),
        target_external_id: "msg-in-1".into(),
        name: "thumbs_up".into(),
    };
    let rresp = posts
        .push(&host, &sense, 51, method::REACTION, &react, None)
        .next();
    assert!(matches!(
        rresp,
        Frame::Response {
            id: 51,
            outcome: Ok(_)
        }
    ));

    let calls = bb_calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|(u, b)| u.starts_with("/api/v1/message/text")
                && b["selectedMessageGuid"] == "msg-in-1")
    );
    assert!(
        calls
            .iter()
            .any(|(u, b)| u.starts_with("/api/v1/message/react") && b["reaction"] == "like")
    );
    drop(calls);

    // Idempotent replay returns cached receipt without hitting BlueBubbles again.
    // Only sends count: the sense also looks things up in BlueBubbles by itself meanwhile.
    let sends = || {
        let calls = bb_calls.lock().unwrap();
        calls
            .iter()
            .filter(|(u, _)| {
                ["text", "attachment", "react"]
                    .iter()
                    .any(|send| u.starts_with(&format!("/api/v1/message/{send}")))
            })
            .count()
    };
    let before = sends();
    assert!(before > 0);
    assert!(matches!(
        outbound(52, &out),
        Frame::Response {
            id: 52,
            outcome: Ok(_)
        }
    ));
    assert_eq!(sends(), before);

    // Stream start -> final edits the message cleanly via BlueBubbles private API.
    let s_start = OutboundParams {
        meta: host.meta(),
        idempotency_key: "st-1".into(),
        transport: "imessage".into(),
        conversation_id: "iMessage;-;+15550199".into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::StreamStart,
        stream_id: Some("stream-bb-1".into()),
        text: "Thinking...".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(matches!(
        outbound(53, &s_start),
        Frame::Response {
            id: 53,
            outcome: Ok(_)
        }
    ));
    let s_final = OutboundParams {
        meta: host.meta(),
        idempotency_key: "st-2".into(),
        transport: "imessage".into(),
        conversation_id: "iMessage;-;+15550199".into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::StreamFinal,
        stream_id: Some("stream-bb-1".into()),
        text: "Final complete answer.".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(matches!(
        outbound(54, &s_final),
        Frame::Response {
            id: 54,
            outcome: Ok(_)
        }
    ));
    assert!(
        bb_calls
            .lock()
            .unwrap()
            .iter()
            .any(|(u, _)| u.contains("/edit"))
    );

    sense.stop();
}

#[derive(Debug)]
enum FirstText {
    NoPlan,
    Planned,
    Reserved { since_ms: u64 },
    MessageIdSaved,
    ReceiptSaved,
}

// Request 77 has a fresh log and a single text. Read only committed milestones, never
// the handler's mutex (held across HTTP) or the contents of a message or receipt.
fn first_text_progress(log: &std::path::Path) -> rusqlite::Result<FirstText> {
    use rusqlite::{Connection, OpenFlags, OptionalExtension};

    let db = Connection::open_with_flags(log, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::ZERO)?;
    let stage = db
        .query_row(
            "SELECT since, guid IS NOT NULL, receipt IS NOT NULL
             FROM parts JOIN sends USING (key) WHERE slot = 0",
            [],
            |row| {
                Ok(match (row.get(0)?, row.get(1)?, row.get(2)?) {
                    (_, _, true) => FirstText::ReceiptSaved,
                    (_, true, _) => FirstText::MessageIdSaved,
                    (Some(since_ms), _, _) => FirstText::Reserved { since_ms },
                    (None, _, _) => FirstText::Planned,
                })
            },
        )
        .optional()?;
    Ok(stage.unwrap_or(FirstText::NoPlan))
}

#[test]
fn loopback_http_defaults_true_and_proactive_outbound_sends_to_existing_chat_guid() {
    assert!(sense_imessage::is_loopback_http_url(
        "http://127.0.0.1:1234"
    ));
    assert!(sense_imessage::is_loopback_http_url(
        "http://localhost:1234"
    ));
    assert!(sense_imessage::is_loopback_http_url("http://[::1]:1234"));
    assert!(!sense_imessage::is_loopback_http_url(
        "http://example.test:1234"
    ));
    assert!(!sense_imessage::is_loopback_http_url(
        "https://127.0.0.1:1234"
    ));

    let staging = tempfile::tempdir().unwrap();
    let log = staging.path().join("deliveries.db");
    let at_post = log.clone();
    let (tx, observed) = mpsc::channel();
    let (bb_addr, bb_calls, posts) = mock_with(move |path, _| {
        if path == "/api/v1/message/text" {
            // The reservation must be visible to another reader before the stand-in answers.
            let _ = tx.send((ouro_sense_sdk::now_ms(), first_text_progress(&at_post)));
        }
        None
    })
    .unwrap();
    let (host, connector) = MockHost::new("tok-bb-pro", Limits::default(), true);

    // IMessageConfig::new defaults allow_loopback_http = true for http://127.0.0.1 / http://localhost!
    let mut cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb_addr}"),
        "bb-pass",
        "hook-secret",
        staging.path().to_path_buf(),
    );
    cfg.outbound.verdict_wait = Duration::ZERO;
    assert!(cfg.allow_loopback_http);

    let remote_http = IMessageConfig::new(
        "127.0.0.1:0",
        "http://example.test:1234",
        "bb-pass",
        "hook-secret",
        staging.path().to_path_buf(),
    );
    assert!(!remote_http.allow_loopback_http);

    let sense =
        IMessageSense::start(cfg, "tok-bb-pro", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(PATIENCE));

    // Proactive outbound send (no prior inbound webhook) to an existing chatGuid works cleanly.
    let chat_guid = "iMessage;-;+15550100001";
    let out = OutboundParams {
        meta: host.meta(),
        idempotency_key: "pro-imsg-1".into(),
        transport: "imessage".into(),
        conversation_id: chat_guid.into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "Proactive check-in".into(),
        composed_ui: None,
        attachments: vec![],
    };
    let submitted = ouro_sense_sdk::now_ms();
    let attempt = posts.push(&host, &sense, 77, method::OUTBOUND, &out, None);
    let resp = host.next();
    let elapsed = ouro_sense_sdk::now_ms().saturating_sub(submitted);
    let observation = observed.try_recv();
    let receipt = match resp {
        Some(Frame::Response {
            id: 77,
            outcome: Ok(v),
        }) => v,
        other => {
            let failure = match other {
                None => attempt.missing(),
                Some(Frame::Request { id, .. }) => format!("got request {id}"),
                Some(Frame::Notification { .. }) => "got a notification".into(),
                Some(Frame::Response { id, outcome }) => match outcome {
                    Ok(_) => format!("got success for request {id}"),
                    Err(e) => format!("got error {} for request {id}", e.code),
                },
            };
            panic!(
                "expected success for request 77, {failure}; submitted at {submitted} ms; \
                 at text POST: {observation:?}; delivery log after {elapsed} ms: {:?}",
                first_text_progress(&log)
            );
        }
    };
    assert_eq!(receipt["external_message_id"], "bb-sent-1");
    let (posted, progress) = observation.expect("text POST before receipt");
    let Ok(FirstText::Reserved { since_ms }) = progress else {
        panic!("expected a committed reservation at the text POST, saw {progress:?}");
    };
    // `since` is sampled after the plan commits and just before reserving the part.
    eprintln!(
        "Request 77: reservation started at +{} ms, stand-in read text at +{} ms, host frame at +{elapsed} ms",
        since_ms.saturating_sub(submitted),
        posted.saturating_sub(submitted)
    );

    let calls = bb_calls.lock().unwrap();
    let mut texts = calls
        .iter()
        .filter(|(u, _)| u.starts_with("/api/v1/message/text"));
    let sent = texts.next().expect("POST /api/v1/message/text");
    assert!(texts.next().is_none(), "request 77 posted twice");
    assert_eq!(sent.1["chatGuid"], chat_guid);
    assert_eq!(sent.1["message"], "Proactive check-in");
    assert!(sent.1.get("selectedMessageGuid").is_none());
    drop(calls);

    sense.stop();
}

enum ScriptedReply {
    Status(u16, String),
    Delay(Duration, u16, String),
}

fn start_scripted_bb(
    replies: Vec<ScriptedReply>,
) -> std::io::Result<(std::net::SocketAddr, Posts)> {
    let server = tiny_http::Server::http("127.0.0.1:0").map_err(std::io::Error::other)?;
    let addr = server
        .server_addr()
        .to_ip()
        .ok_or_else(|| std::io::Error::other("no ip"))?;
    let mut replies = replies.into_iter();
    let posts = Posts::default();
    let probe = posts.clone();
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            let path = req.url().split('?').next().unwrap();
            if *req.method() == tiny_http::Method::Post && path == "/api/v1/message/query" {
                let ask: Value = serde_json::from_str(&body).unwrap();
                let reply = json!({"status": 200, "data": [], "metadata": {
                    "offset": 0, "limit": ask["limit"], "total": 0, "count": 0
                }});
                let _ = req.respond(tiny_http::Response::from_string(reply.to_string()));
                continue;
            }
            if *req.method() == tiny_http::Method::Get
                && let Some(guid) = path.strip_prefix("/api/v1/message/")
            {
                let error = guid
                    .split_once("-error-")
                    .and_then(|(_, n)| n.parse::<i64>().ok());
                let (status, data) = match error {
                    Some(error) => (200, json!({"error": error, "dateDelivered": null})),
                    None => (404, Value::Null),
                };
                let reply = json!({"status": status, "data": data}).to_string();
                let _ = req.respond(
                    tiny_http::Response::from_string(reply)
                        .with_status_code(tiny_http::StatusCode(status as u16)),
                );
                continue;
            }
            if *req.method() != tiny_http::Method::Post || path != "/api/v1/message/text" {
                let _ = req.respond(tiny_http::Response::empty(404));
                continue;
            }
            let next = replies.next().unwrap_or_else(|| {
                ScriptedReply::Status(500, json!({"message": "unexpected text send"}).to_string())
            });
            let responded = probe.received(&req, Some(&body));
            let reply = move |code, payload: String| {
                let response = tiny_http::Response::from_string(payload)
                    .with_status_code(tiny_http::StatusCode(code));
                responded(req.respond(response));
            };
            match next {
                ScriptedReply::Status(code, payload) => reply(code, payload),
                ScriptedReply::Delay(delay, code, payload) => {
                    std::thread::spawn(move || {
                        std::thread::sleep(delay);
                        reply(code, payload);
                    });
                }
            }
        }
    });
    Ok((addr, posts))
}

fn get_health(listen: std::net::SocketAddr) -> Result<(u16, Value), String> {
    let url = format!("http://{listen}/health");
    match ureq::get(&url).call() {
        Ok(resp) => {
            if resp.content_type() != "application/json" {
                return Err(format!(
                    "expected application/json, got {}",
                    resp.content_type()
                ));
            }
            let status = resp.status();
            let text = resp.into_string().map_err(|e| e.to_string())?;
            let json = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            Ok((status, json))
        }
        Err(ureq::Error::Status(status, resp)) => {
            if resp.content_type() != "application/json" {
                return Err(format!(
                    "expected application/json, got {}",
                    resp.content_type()
                ));
            }
            let text = resp.into_string().map_err(|e| e.to_string())?;
            let json = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            Ok((status, json))
        }
        Err(e) => Err(format!("GET /health failed: {e}")),
    }
}

fn send_outbound(
    host: &MockHost,
    sense: &IMessageSense,
    posts: &Posts,
    id: u64,
    key: &str,
    text: &str,
) -> Result<Result<Value, ouro_sense_sdk::RpcError>, String> {
    let out = OutboundParams {
        meta: host.meta(),
        idempotency_key: key.into(),
        transport: "imessage".into(),
        conversation_id: "iMessage;-;+15550100002".into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: text.into(),
        composed_ui: None,
        attachments: vec![],
    };
    let attempt = posts.push(host, sense, id, method::OUTBOUND, &out, Some(key));
    // Other frames the sense sends meanwhile, such as a `sense.health` beat, are kept for later.
    host.next_response(id).ok_or_else(|| attempt.missing())
}

#[test]
fn health_endpoint_tracks_consecutive_send_failures_and_recovers() {
    let (bb_addr, posts) = start_scripted_bb(vec![
        ScriptedReply::Status(
            500,
            json!({
                "status": 500,
                "message": "Failed to send message!",
                "error": {
                    "type": "Server Error",
                    "message": "Not authorized to send Apple events to Messages. (-1743)"
                }
            })
            .to_string(),
        ),
        ScriptedReply::Status(
            500,
            json!({
                "status": 500,
                "error": {
                    "message": "Not authorized to send Apple events to Messages. (-1743)"
                }
            })
            .to_string(),
        ),
        ScriptedReply::Status(
            200,
            json!({"status": 200, "data": {"guid": "bb-recovered-1"}}).to_string(),
        ),
        ScriptedReply::Status(503, json!({"message": "Private API offline"}).to_string()),
        ScriptedReply::Status(502, json!({"message": "Bad gateway"}).to_string()),
    ])
    .unwrap();

    let (host, connector) = MockHost::new("tok-bb-health", Limits::default(), true);
    let staging = tempfile::tempdir().unwrap();
    let cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb_addr}"),
        "bb-secret-pass",
        "hook-secret",
        staging.path().to_path_buf(),
    );
    let sense = IMessageSense::start(
        cfg,
        "tok-bb-health",
        Arc::new(connector),
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    let listen = sense.local_addr().unwrap();

    // 1. Starts 200 OK with ok: true and 0 consecutive failures.
    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true);
    assert_eq!(body["consecutive_send_failures"], 0);
    assert!(body["last_success_ms"].is_null());
    assert!(body.get("last_error").is_none());

    // 2. A server failure without a refusal leaves delivery unknown and /health 200 with count 1.
    let err1 = send_outbound(&host, &sense, &posts, 101, "fail-1", "first try")
        .unwrap()
        .unwrap_err();
    assert_eq!(err1.code, code::UNCONFIRMED);
    assert!(err1.message.contains("-1743"));
    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true);
    assert_eq!(body["consecutive_send_failures"], 1);
    assert!(body["last_error"].as_str().unwrap().contains("-1743"));
    assert!(body["last_failure_ms"].as_u64().is_some());
    assert!(body["last_success_ms"].is_null());

    // 3. Second consecutive failure flips /health to 503 Service Unavailable with ok: false.
    let err2 = send_outbound(&host, &sense, &posts, 102, "fail-2", "second try")
        .unwrap()
        .unwrap_err();
    assert_eq!(err2.code, code::UNCONFIRMED);
    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 503);
    assert_eq!(body["ok"], false);
    assert_eq!(body["consecutive_send_failures"], 2);
    assert!(body["last_error"].as_str().unwrap().contains("-1743"));
    assert!(body["last_failure_ms"].as_u64().is_some());
    assert!(body["last_success_ms"].is_null());

    // 4. A send BlueBubbles accepts proves nothing; its delivery receipt recovers /health.
    let ok = send_outbound(&host, &sense, &posts, 103, "ok-1", "recovered")
        .unwrap()
        .unwrap();
    assert_eq!(ok["external_message_id"], "bb-recovered-1");
    let (status, body) = get_health(listen).unwrap();
    assert_eq!((status, &body["ok"]), (503, &json!(false)));
    assert!(body["unproven_since_ms"].as_u64().is_some());
    post_own(
        listen,
        "updated-message",
        "bb-recovered-1",
        json!({"dateDelivered": ouro_sense_sdk::now_ms() + 1}),
    );
    let (status, body) = get_health(listen).unwrap();
    assert!(body.get("unproven_since_ms").is_none(), "{body}");
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true);
    assert_eq!(body["consecutive_send_failures"], 0);
    assert!(body.get("last_error").is_none());
    let first_success_ms = body["last_success_ms"].as_u64().unwrap();
    assert!(first_success_ms > 0);

    // 5. Degrading again preserves last_success_ms while reporting 503 after 2 failures.
    let err3 = send_outbound(&host, &sense, &posts, 104, "fail-3", "blip")
        .unwrap()
        .unwrap_err();
    assert_eq!(err3.code, code::UNCONFIRMED);
    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true);
    assert_eq!(body["consecutive_send_failures"], 1);
    assert_eq!(body["last_success_ms"], first_success_ms);

    let err4 = send_outbound(&host, &sense, &posts, 105, "fail-4", "down again")
        .unwrap()
        .unwrap_err();
    assert_eq!(err4.code, code::UNCONFIRMED);
    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 503);
    assert_eq!(body["ok"], false);
    assert_eq!(body["consecutive_send_failures"], 2);
    assert_eq!(body["last_success_ms"], first_success_ms);
    assert!(body["last_error"].as_str().unwrap().contains("502"));

    sense.stop();
}

#[test]
fn send_text_timeouts_leave_delivery_unknown_without_counting_as_failures_or_leaking_secrets() {
    let password = "ultra-secret-bb-password-999";
    let (bb_addr, posts) = start_scripted_bb(vec![
        ScriptedReply::Delay(
            Duration::from_millis(350),
            200,
            json!({"status": 200, "data": {"guid": "late-1"}}).to_string(),
        ),
        ScriptedReply::Delay(
            Duration::from_millis(350),
            200,
            json!({"status": 200, "data": {"guid": "late-2"}}).to_string(),
        ),
        ScriptedReply::Status(
            200,
            json!({"status": 200, "data": {"guid": "bb-after-timeout"}}).to_string(),
        ),
    ])
    .unwrap();

    let (host, connector) = MockHost::new("tok-bb-timeout", Limits::default(), true);
    let staging = tempfile::tempdir().unwrap();
    let mut cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb_addr}"),
        password,
        "hook-secret",
        staging.path().to_path_buf(),
    );
    cfg.request_timeout = Duration::from_millis(100);
    let sense = IMessageSense::start(
        cfg,
        "tok-bb-timeout",
        Arc::new(connector),
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    let listen = sense.local_addr().unwrap();

    let err1 = send_outbound(&host, &sense, &posts, 201, "to-1", "first timeout")
        .unwrap()
        .unwrap_err();
    eprintln!("No independent status: {}", err1.message);
    assert_eq!(err1.code, code::UNCONFIRMED);
    assert!(err1.message.contains("timed out"), "got: {}", err1.message);
    assert!(err1.message.contains("Delivery is unknown"));
    assert!(!err1.message.contains("crash") && !err1.message.contains("disconnected"));
    assert_eq!(err1.data, None);
    assert!(!err1.message.contains(password));
    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["consecutive_send_failures"], 0);
    assert_eq!(body["unanswered_sends"], 1);

    let err2 = send_outbound(&host, &sense, &posts, 202, "to-2", "second timeout")
        .unwrap()
        .unwrap_err();
    assert_eq!(err2.code, code::UNCONFIRMED);
    assert!(!err2.message.contains(password));
    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 200, "nobody has looked for them in the chat yet");
    assert_eq!(body["consecutive_send_failures"], 0);
    assert_eq!(body["unanswered_sends"], 2);
    assert!(!body.to_string().contains(password));

    let ok = send_outbound(&host, &sense, &posts, 203, "to-3", "recovered")
        .unwrap()
        .unwrap();
    assert_eq!(ok["external_message_id"], "bb-after-timeout");
    let delivered = json!({"dateDelivered": ouro_sense_sdk::now_ms() + 1});
    post_own(listen, "updated-message", "bb-after-timeout", delivered);
    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true);
    assert_eq!(body["consecutive_send_failures"], 0);
    assert_eq!(body["unanswered_sends"], 0);
    assert!(body.get("last_error").is_none());

    sense.stop();
}

type Rows = Arc<Mutex<Vec<Value>>>;

/// A handler whose every text, alone or with files, gets no answer in time. The chat holds `rows`.
fn unanswered_sends(
    health: Arc<sense_imessage::SendHealth>,
) -> (sense_imessage::IMessageHandler, Rows) {
    let rows = Rows::default();
    let chat = Arc::clone(&rows);
    let (addr, _, _) = mock_with(move |path, _| match path {
        "/api/v1/message/text" | "/api/v1/message/multipart" => {
            Some(json!({"status": 504, "message": "Timeout"}))
        }
        "/api/v1/server/info" => Some(json!({"status": 200, "data": {"server_version": "1.9.9"}})),
        "/api/v1/attachment/upload" => Some(json!({"status": 200, "data": {"path": "kept/file"}})),
        path if path.starts_with("/api/v1/chat/") && path.ends_with("/message") => {
            Some(json!({"status": 200, "data": *chat.lock().unwrap()}))
        }
        // Each attachment's id is what is in it.
        path if path.ends_with("/download") => Some(json!(path.split('/').nth(4))),
        _ => None,
    })
    .unwrap();
    let api = sense_imessage::BlueBubblesApi::with_send_health(
        sense_imessage::BlueBubblesConfig {
            base_url: format!("http://{addr}"),
            password: "pass".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        },
        health,
    )
    .unwrap();
    let handler = sense_imessage::IMessageHandler::new(
        Arc::new(api),
        sense_imessage::OutboundConfig::default(),
        Arc::new(NullSink),
        Arc::new(sense_imessage::ShutdownSignal::default()),
    );
    (handler, rows)
}

/// Sends a text that gets no answer, and returns its row as Messages would keep it, made only
/// after the sense gave up on it.
fn send_unanswered(handler: &sense_imessage::IMessageHandler, key: &str, text: &str) -> Value {
    use ouro_sense_sdk::SenseHandler;
    let mut out = stream_frame(OutboundKind::Message, key, text);
    out.stream_id = None;
    let error = handler.outbound(out).unwrap_err();
    assert_eq!(error.code, code::UNCONFIRMED);
    std::thread::sleep(Duration::from_millis(5));
    json!({"guid": format!("row-{key}"), "isFromMe": true, "text": text,
        "attachments": [], "error": 0, "dateDelivered": null, "isDelivered": false,
        "dateCreated": ouro_sense_sdk::now_ms()})
}

#[test]
fn a_slow_send_that_was_delivered_is_unproven_until_its_own_receipt() {
    let kept = tempfile::tempdir().unwrap();
    let file = kept.path().join("send-health.json");
    let health = Arc::new(sense_imessage::SendHealth::kept_in(file.clone()));
    let (handler, rows) = unanswered_sends(Arc::clone(&health));
    let began = ouro_sense_sdk::now_ms();
    let mut row = send_unanswered(&handler, "slow", "Dinner is at seven");
    let sent = health.snapshot();
    assert!(sent.ok);
    assert_eq!(
        (sent.consecutive_send_failures, sent.unanswered_sends),
        (0, 1)
    );
    assert!(sent.unproven_since_ms >= Some(began));
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(!saved.contains("Dinner"), "the words aren't kept: {saved}");
    let restarted = sense_imessage::SendHealth::kept_in(file.clone()).snapshot();
    assert_eq!(restarted.unanswered_sends, 1, "a restart forgets nothing");

    // The same words in the chat before and after it aren't this send.
    let again = |guid: &str, at: u64| {
        let mut other = row.clone();
        other["guid"] = json!(guid);
        other["dateCreated"] = json!(at);
        other["dateDelivered"] = json!(at + 60_000);
        other
    };
    let later = ouro_sense_sdk::now_ms() + 60_000;
    *rows.lock().unwrap() = vec![again("before", began - 60_000), again("after", later)];
    handler.tick(began + 61_000);
    let missing = health.snapshot();
    assert_eq!(missing.unanswered_sends, 1);
    assert!(missing.ok, "one alone is never red");

    // Its own receipt, seventeen seconds on, with no later text. The receipt's id is news here,
    // so the next tick looks in the chat again.
    row["dateDelivered"] = json!(began + 17_000);
    rows.lock().unwrap().push(row);
    handler.tick(began + 62_000);
    assert_eq!(health.snapshot().unanswered_sends, 1, "no look is due yet");
    health.record_verdict("row-slow", &Ok(began + 17_000));
    handler.tick(began + 63_000);
    let settled = health.snapshot();
    assert!(settled.ok);
    assert_eq!(
        (settled.consecutive_send_failures, settled.unanswered_sends),
        (0, 0)
    );
    assert_eq!(settled.unproven_since_ms, None);
    let restarted = sense_imessage::SendHealth::kept_in(file).snapshot();
    assert_eq!(restarted.unanswered_sends, 0);
}

#[test]
fn a_slow_send_of_files_and_text_together_is_found_by_all_it_held() {
    use ouro_sense_sdk::SenseHandler;
    let health = Arc::new(sense_imessage::SendHealth::new());
    let (handler, rows) = unanswered_sends(Arc::clone(&health));
    let folder = tempfile::tempdir().unwrap();
    let mut out = stream_frame(OutboundKind::Message, "trip", "Here are both maps");
    out.stream_id = None;
    // BlueBubbles leaves the quotes out of the name.
    for (name, saved, inside) in [
        ("\"a\".png", "a.png", "\"north\""),
        ("b.png", "b.png", "\"south\""),
    ] {
        let path = folder.path().join(saved);
        std::fs::write(&path, inside).unwrap();
        out.attachments.push(ouro_sense_sdk::AttachmentRef {
            handle: name.into(),
            name: Some(name.into()),
            mime: "image/png".into(),
            path: Some(path.to_string_lossy().into()),
            bytes: inside.len() as u64,
        });
    }
    assert_eq!(handler.outbound(out).unwrap_err().code, code::UNCONFIRMED);
    assert_eq!(health.snapshot().unanswered_sends, 1);

    std::thread::sleep(Duration::from_millis(5));
    let now = ouro_sense_sdk::now_ms();
    let file =
        |name: &str, inside: &str| json!({"guid": inside, "transferName": name, "totalBytes": 7});
    let row = |text: &str, files: Value| {
        json!({"guid": "row-trip", "isFromMe": true, "text": text, "attachments": files,
            "error": 0, "isDelivered": true, "dateCreated": now, "dateDelivered": now})
    };
    let words = "\u{fffc}\u{fffc}Here are both maps";
    let both = json!([file("b.png", "south"), file("a.png", "north")]);
    let others = [
        row("\u{fffc}\u{fffc}Here are two maps", both.clone()),
        row(words, json!([file("a.png", "north")])),
        row(
            words,
            json!([file("b.png", "south"), file("a.png", "north"), {"guid": "x"}]),
        ),
        row(
            words,
            json!([file("b.png", "south"), file("a.png", "other")]),
        ),
    ];
    // A receipt no send accounts for makes the next tick look again.
    let look = |held: Value| {
        *rows.lock().unwrap() = vec![held];
        health.record_verdict("row-trip", &Ok(now));
        handler.tick(now + 61_000);
        health.snapshot().unanswered_sends
    };
    for other in others {
        assert_eq!(look(other.clone()), 1, "another message: {other}");
    }
    assert_eq!(look(row(words, both)), 0);
    assert!(health.snapshot().ok);
}

#[test]
fn a_slow_send_in_the_chat_is_settled_only_once_messages_says_it_was_delivered() {
    for evidence in ["dateDelivered", "isDelivered"] {
        let health = Arc::new(sense_imessage::SendHealth::new());
        let (handler, rows) = unanswered_sends(Arc::clone(&health));
        let row = send_unanswered(&handler, "slow", "Dinner is at seven");
        assert!(row.get("isSent").is_none());
        let began = ouro_sense_sdk::now_ms();
        for (field, value) in [
            ("dateDelivered", Value::Null),
            ("dateDelivered", json!(0)),
            ("dateDelivered", json!(-1)),
            ("dateDelivered", json!("invalid")),
            ("isDelivered", json!("true")),
            ("error", Value::Null),
            ("error", json!("0")),
        ] {
            let mut uncertain = row.clone();
            uncertain[field] = value;
            *rows.lock().unwrap() = vec![uncertain.clone()];
            health.record_verdict("row-slow", &Ok(began));
            handler.tick(began + 61_000);
            assert_eq!(
                health.snapshot().unanswered_sends,
                1,
                "no delivery evidence: {uncertain}"
            );
        }

        let mut delivered = row;
        delivered[evidence] = if evidence == "isDelivered" {
            json!(true)
        } else {
            json!(began)
        };
        for error in [Value::Null, json!("0"), json!(22)] {
            let mut uncertain = delivered.clone();
            uncertain["error"] = error;
            *rows.lock().unwrap() = vec![uncertain.clone()];
            health.record_verdict("row-slow", &Ok(began));
            handler.tick(began + 62_000);
            assert_eq!(
                health.snapshot().unanswered_sends,
                1,
                "delivery without a clear zero error: {uncertain}"
            );
        }

        *rows.lock().unwrap() = vec![delivered];
        health.record_verdict("row-slow", &Ok(began));
        handler.tick(began + 63_000);
        assert_eq!(health.snapshot().unanswered_sends, 0, "{evidence}");
    }
}

#[test]
fn a_delivery_flag_without_a_time_does_not_settle_a_later_unanswered_send() {
    let health = Arc::new(sense_imessage::SendHealth::new());
    let (handler, rows) = unanswered_sends(Arc::clone(&health));
    let mut row = send_unanswered(&handler, "first", "Dinner is at seven");
    send_unanswered(&handler, "later", "Bring the map");
    row["isDelivered"] = json!(true);
    rows.lock().unwrap().push(row);
    handler.tick(ouro_sense_sdk::now_ms() + 61_000);
    assert_eq!(health.snapshot().unanswered_sends, 1);
    assert!(health.snapshot().ok);
}

#[test]
fn slow_sends_that_failed_or_never_show_up_turn_health_red() {
    let health = Arc::new(sense_imessage::SendHealth::new());
    let (handler, _) = unanswered_sends(Arc::clone(&health));
    send_unanswered(&handler, "one", "First");
    send_unanswered(&handler, "two", "Second");
    assert!(health.snapshot().ok, "nobody has looked yet");
    handler.tick(ouro_sense_sdk::now_ms() + 61_000);
    let missing = health.snapshot();
    assert!(!missing.ok);
    assert_eq!(
        (missing.consecutive_send_failures, missing.unanswered_sends),
        (0, 2)
    );

    let health = Arc::new(sense_imessage::SendHealth::new());
    let (handler, rows) = unanswered_sends(Arc::clone(&health));
    for key in ["three", "four"] {
        let mut row = send_unanswered(&handler, key, key);
        row["error"] = json!(22);
        rows.lock().unwrap().push(row);
    }
    handler.tick(ouro_sense_sdk::now_ms() + 61_000);
    let failed = health.snapshot();
    assert!(!failed.ok);
    assert_eq!(
        (failed.consecutive_send_failures, failed.unanswered_sends),
        (2, 0)
    );
    assert!(failed.last_error.unwrap().contains("(Messages error 22)"));
}

#[test]
fn slow_sends_in_a_row_that_were_all_delivered_leave_health_green() {
    let health = Arc::new(sense_imessage::SendHealth::new());
    let (handler, rows) = unanswered_sends(Arc::clone(&health));
    for key in ["one", "two"] {
        let mut row = send_unanswered(&handler, key, key);
        row["dateDelivered"] = row["dateCreated"].clone();
        rows.lock().unwrap().push(row);
    }
    handler.tick(ouro_sense_sdk::now_ms() + 61_000);
    let delivered = health.snapshot();
    assert!(delivered.ok);
    assert_eq!(
        (
            delivered.consecutive_send_failures,
            delivered.unanswered_sends
        ),
        (0, 0)
    );
}

/// A later message with the same words can still be the first send's when the second never left.
#[test]
fn a_resend_bluebubbles_never_got_does_not_end_the_search_for_the_first() {
    use ouro_sense_sdk::SenseHandler;
    use std::io::{BufRead, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    // It answers the first text too late, and then BlueBubbles is gone.
    let server = std::thread::spawn(move || {
        loop {
            let mut stream = listener.accept().unwrap().0;
            let mut request = std::io::BufReader::new(stream.try_clone().unwrap());
            let (mut first, mut length) = (String::new(), 0);
            request.read_line(&mut first).unwrap();
            loop {
                let mut line = String::new();
                request.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap();
                }
            }
            request.read_exact(&mut vec![0; length]).unwrap();
            let answer =
                "HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream.write_all(answer.as_bytes()).unwrap();
            if first.contains("/api/v1/message/text") {
                return;
            }
        }
    });
    let kept = tempfile::tempdir().unwrap();
    let file = kept.path().join("send-health.json");
    let api = sense_imessage::BlueBubblesApi::with_send_health(
        sense_imessage::BlueBubblesConfig {
            base_url: format!("http://{addr}"),
            password: "pass".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        },
        Arc::new(sense_imessage::SendHealth::kept_in(file.clone())),
    )
    .unwrap();
    let handler = sense_imessage::IMessageHandler::new(
        Arc::new(api),
        sense_imessage::OutboundConfig::default(),
        Arc::new(NullSink),
        Arc::new(sense_imessage::ShutdownSignal::default()),
    );
    send_unanswered(&handler, "first", "Dinner is at seven");
    server.join().unwrap();
    let kept =
        || -> Value { serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap() };
    let before = kept();
    assert_eq!(before["unanswered"].as_array().unwrap().len(), 1);

    let mut again = stream_frame(OutboundKind::Message, "again", "Dinner is at seven");
    again.stream_id = None;
    let error = handler.outbound(again).unwrap_err();
    assert_eq!(error.data.unwrap()["nothing_sent"], true);
    let after = kept();
    assert_eq!(after["consecutive_send_failures"], 1);
    assert_eq!(after["unanswered"], before["unanswered"]);
}

/// BlueBubbles posting what became of a text this Mac sent.
fn post_own(listen: std::net::SocketAddr, event: &str, guid: &str, more: Value) {
    let mut data = json!({"guid": guid, "isFromMe": true, "chatGuid": "iMessage;-;+15550199",
        "dateCreated": 1, "text": "hi"});
    data.as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    let answer = ureq::post(&format!("http://{listen}/webhook"))
        .set("X-BlueBubbles-Secret", "hook-secret")
        .send_string(&json!({"type": event, "data": data}).to_string())
        .unwrap();
    assert_eq!(answer.into_string().unwrap(), "ignored");
}

/// Messages can fail a text after BlueBubbles accepted it. The agent hears it failed, health
/// counts it once, and a retry sends it again.
#[test]
fn a_text_messages_fails_after_bluebubbles_accepted_it_is_not_delivered() {
    let accepted = |guid: &str| {
        ScriptedReply::Status(
            200,
            json!({"status": 200, "data": {"guid": guid}}).to_string(),
        )
    };
    let (bb, posts) =
        start_scripted_bb(vec![accepted("late-error-22"), accepted("late-2")]).unwrap();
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
    assert!(sense.client().wait_connected(PATIENCE));
    let listen = sense.local_addr().unwrap();
    let health = || get_health(listen).unwrap().1;
    assert!(
        health()["unproven_since_ms"].is_u64(),
        "a start proves nothing"
    );

    let failed = send_outbound(&host, &sense, &posts, 1, "k", "hi")
        .unwrap()
        .unwrap_err();
    assert_eq!(failed.code, code::RETRYABLE);
    assert!(failed.message.contains("(Messages error 22)"), "{failed:?}");
    // BlueBubbles posting the same failure doesn't count it again.
    post_own(
        listen,
        "message-send-error",
        "late-error-22",
        json!({"error": 22}),
    );
    assert_eq!(health()["consecutive_send_failures"], 1);

    let sent = send_outbound(&host, &sense, &posts, 2, "k", "hi")
        .unwrap()
        .unwrap();
    assert_eq!(sent["external_message_id"], "late-2");
    let delivered = json!({"dateDelivered": ouro_sense_sdk::now_ms() + 1});
    post_own(listen, "updated-message", "phone-sent", delivered.clone());
    assert_eq!(
        health()["consecutive_send_failures"],
        1,
        "another device's text"
    );
    post_own(listen, "updated-message", "late-2", delivered);
    assert_eq!(health()["consecutive_send_failures"], 0);
    assert!(health()["unproven_since_ms"].is_null());
    sense.stop();
}

/// A failure the send waited for is new, whatever came in meanwhile, and one found later never
/// moves the last failure back.
#[test]
fn a_failure_is_timed_by_when_it_was_found() {
    let health = sense_imessage::SendHealth::new();
    let now = ouro_sense_sdk::now_ms();
    let failed = Err("Messages error 22".to_string());
    health.record_accepted(now - 2_000, "a");
    health.record_received(now + 3_600_000);
    health.record_verdict("a", &failed);
    assert_eq!(health.snapshot().consecutive_send_failures, 1);
    assert!(health.snapshot().unproven_since_ms.is_some());

    let health = sense_imessage::SendHealth::new();
    health.record_accepted(now, "b");
    health.record_failure(now + 30_000, "refused");
    assert_eq!(health.due_a_look(now + 61_000), ["b"]);
    health.record_verdict("b", &failed);
    assert_eq!(health.snapshot().last_failure_ms, Some(now + 30_000));
}

/// A message in parts names the ones that failed, and a retry sends only those.
#[test]
fn a_message_in_parts_says_which_did_not_go_out() {
    use ouro_sense_sdk::SenseHandler;
    let accepted = |guid: &str| {
        ScriptedReply::Status(
            200,
            json!({"status": 200, "data": {"guid": guid}}).to_string(),
        )
    };
    let (bb, _) = start_scripted_bb(vec![
        accepted("part-1"),
        accepted("part-error-22"),
        accepted("part-2-again"),
        accepted("first-error-22"),
        accepted("second"),
        ScriptedReply::Status(500, helper_offline().to_string()),
    ])
    .unwrap();
    let handler = sense_imessage::IMessageHandler::new(
        Arc::new(
            sense_imessage::BlueBubblesApi::new(sense_imessage::BlueBubblesConfig {
                base_url: format!("http://{bb}"),
                password: "pass".into(),
                allow_loopback_http: true,
                timeout: Duration::from_secs(5),
            })
            .unwrap(),
        ),
        sense_imessage::OutboundConfig::default(),
        Arc::new(NullSink),
        Arc::new(sense_imessage::ShutdownSignal::default()),
    );
    let send = || {
        handler.outbound(OutboundParams {
            meta: ouro_sense_sdk::HostMeta {
                nonce: "n".into(),
                seq: 1,
            },
            idempotency_key: "k".into(),
            transport: "imessage".into(),
            conversation_id: "iMessage;-;+15550199".into(),
            thread_id: None,
            in_reply_to: None,
            kind: OutboundKind::Message,
            stream_id: None,
            text: format!("{}\n\n{}", "a".repeat(1_500), "b".repeat(1_500)),
            composed_ui: None,
            attachments: vec![],
        })
    };
    let failed = send().unwrap_err().message;
    assert!(
        failed.ends_with("(Messages error 22). Not sent: text 2. Not known yet: text 1"),
        "{failed}"
    );
    assert_eq!(send().unwrap().external_message_id, "part-1");

    let long = format!("{}\n\n{}", "a".repeat(1_500), "b".repeat(1_500));
    let mut message = stream_frame(OutboundKind::Message, "earlier-part", &long);
    message.stream_id = None;
    let again = || handler.outbound(message.clone()).unwrap_err();
    assert_eq!(again().data, Some(json!({"partial": true})));
    let offline = again();
    assert!(
        offline.message.contains("Helper is not connected"),
        "{offline}"
    );
    assert_eq!(offline.data, Some(json!({"partial": true})));
}

/// Messages fails the first part and takes the second, then refuses the first again.
#[test]
fn a_part_refused_again_does_not_hide_the_one_that_went() {
    use ouro_sense_sdk::SenseHandler;
    let chat = "iMessage;-;+15550199";
    let accepted = |guid: &str| {
        let body = json!({"status": 200, "data": {"guid": guid}});
        ScriptedReply::Status(200, body.to_string())
    };
    let refused = |key: &str| {
        let body = json!({"status": 500, "error": {"message": "Message failed to send!"},
            "data": {"guid": "g", "error": 22, "chatGuid": chat, "isFromMe": true, "isSent": false,
                "tempGuid": format!("ouro:{key}:0")}});
        ScriptedReply::Status(500, body.to_string())
    };
    let (bb, _) = start_scripted_bb(vec![
        accepted("part-error-22"),
        accepted("part-2"),
        refused("k"),
        accepted("part-1-again"),
        refused("alone"),
    ])
    .unwrap();
    let handler = sense_imessage::IMessageHandler::new(
        Arc::new(
            sense_imessage::BlueBubblesApi::new(sense_imessage::BlueBubblesConfig {
                base_url: format!("http://{bb}"),
                password: "pass".into(),
                allow_loopback_http: true,
                timeout: Duration::from_secs(5),
            })
            .unwrap(),
        ),
        sense_imessage::OutboundConfig::default(),
        Arc::new(NullSink),
        Arc::new(sense_imessage::ShutdownSignal::default()),
    );
    let text = format!("{}\n\n{}", "a".repeat(1_500), "b".repeat(1_500));
    let mut two = stream_frame(OutboundKind::Message, "k", &text);
    two.stream_id = None;
    two.conversation_id = chat.into();
    let failed = handler.outbound(two.clone()).unwrap_err();
    assert!(failed.message.contains("Not sent: text 1"), "{failed:?}");

    let again = handler.recover_outbound(two.clone()).unwrap_err();
    assert_eq!(again.data, Some(json!({"partial": true})), "{again:?}");
    assert!(
        again.message.contains("Accepted: text 2. Not sent: text 1"),
        "{again:?}"
    );
    assert_eq!(
        handler.recover_outbound(two).unwrap().external_message_id,
        "part-1-again"
    );

    let mut one = stream_frame(OutboundKind::Message, "alone", "hi");
    one.stream_id = None;
    one.conversation_id = chat.into();
    let nothing = handler.outbound(one).unwrap_err();
    assert_eq!(nothing.data, Some(json!({"nothing_sent": true})));
}

/// The host asks the model again after a refusal, so the reply can say it differently each time.
#[test]
fn a_reply_refused_twice_goes_out_in_other_words_under_its_key() {
    use ouro_sense_sdk::SenseHandler;
    let chat = "iMessage;-;+15550199";
    let refused = || {
        let body = json!({"status": 500, "error": {"message": "Message failed to send!"},
            "data": {"guid": "g", "error": 22, "chatGuid": chat, "isFromMe": true, "isSent": false,
                "tempGuid": "ouro:k:0"}});
        ScriptedReply::Status(500, body.to_string())
    };
    let sent = json!({"status": 200, "data": {"guid": "it-went"}});
    let (bb, asked) = start_scripted_bb(vec![
        refused(),
        refused(),
        ScriptedReply::Status(200, sent.to_string()),
    ])
    .unwrap();
    let handler = sense_imessage::IMessageHandler::new(
        Arc::new(
            sense_imessage::BlueBubblesApi::new(sense_imessage::BlueBubblesConfig {
                base_url: format!("http://{bb}"),
                password: "pass".into(),
                allow_loopback_http: true,
                timeout: Duration::from_secs(5),
            })
            .unwrap(),
        ),
        sense_imessage::OutboundConfig::default(),
        Arc::new(NullSink),
        Arc::new(sense_imessage::ShutdownSignal::default()),
    );
    let says = |text: &str| {
        let mut message = stream_frame(OutboundKind::Message, "k", text);
        message.stream_id = None;
        message.conversation_id = chat.into();
        message
    };
    for words in ["The cake is ordered.", "Yes, the cake is ordered."] {
        let error = handler.outbound(says(words)).unwrap_err();
        assert_eq!(error.data, Some(json!({"nothing_sent": true})), "{error:?}");
    }
    let went = handler.outbound(says("It is ordered.")).unwrap();
    assert_eq!(went.external_message_id, "it-went");
    // What went is never replaced, and a check after a restart still wants the same message.
    for changed in [
        handler.outbound(says("Ordered!")),
        handler.recover_outbound(says("Ordered!")),
    ] {
        let error = changed.unwrap_err();
        assert!(
            error.message.contains("changed under the same key"),
            "{error:?}"
        );
    }
    drop(asked);
}

#[test]
fn a_late_verdict_counts_once_and_only_when_nothing_newer_got_through() {
    let health = sense_imessage::SendHealth::new();
    let now = ouro_sense_sdk::now_ms();
    let failures = || health.snapshot().consecutive_send_failures;
    for (at, guid) in [(1, "a"), (2, "b"), (3, "c")] {
        health.record_accepted(now + at, guid);
    }
    assert!(health.due_a_look(now + 59_000).is_empty());
    assert_eq!(health.due_a_look(now + 61_000), ["a", "b", "c"]);
    assert!(health.due_a_look(now + 61_000).is_empty());
    assert_eq!(health.due_a_look(now + 601_000), ["a", "b", "c"]);
    assert!(health.due_a_look(now + 9_000_000).is_empty());

    let failed = Err("Messages error 22".to_string());
    health.record_verdict("a", &failed);
    health.record_verdict("a", &failed);
    assert_eq!(failures(), 1);
    assert_eq!(health.snapshot().unproven_since_ms, Some(now + 1));
    health.record_verdict("c", &Ok(now + 4));
    health.record_verdict("b", &failed);
    assert_eq!(failures(), 0);
    assert_eq!(health.snapshot().unproven_since_ms, None);
}

fn helper_offline() -> Value {
    json!({
        "status":500, "message":"Message Send Error",
        "error":{"type":"iMessage Error","message":"iMessage Private API Helper is not connected!"}
    })
}

#[test]
fn only_the_helpers_refusal_before_handoff_proves_a_post_never_went() {
    use ouro_sense_sdk::SenseHandler;
    let refusal = helper_offline();
    let mut conflicting = refusal.clone();
    conflicting["data"] = json!({"guid":"already-sent","isSent":true});
    let mut similar = refusal.clone();
    similar["error"]["message"] = json!("iMessage Private API Helper is not connected! Timeout");
    let (bb, _) = start_scripted_bb(vec![
        ScriptedReply::Status(500, conflicting.to_string()),
        ScriptedReply::Status(500, similar.to_string()),
        ScriptedReply::Status(200, refusal.to_string()),
        ScriptedReply::Status(500, refusal.to_string()),
        ScriptedReply::Status(200, json!({"status":200,"data":{"guid":"one"}}).to_string()),
        ScriptedReply::Status(500, refusal.to_string()),
    ])
    .unwrap();
    let handler = stream_handler(bb).unwrap();
    let send = |key, text: &str| {
        let mut p = stream_frame(OutboundKind::Message, key, text);
        p.stream_id = None;
        handler.outbound(p).unwrap_err()
    };
    for key in ["conflicting", "similar", "wrong-status"] {
        assert!(send(key, "hello").data.is_none(), "{key}");
    }
    let refused = send("refused", "hello");
    assert!(refused.message.contains("Helper is not connected"));
    assert_eq!(refused.data.unwrap()["nothing_sent"], true);
    let long = format!("{}\n\n{}", "a".repeat(1_500), "b".repeat(1_500));
    assert_eq!(send("partial", &long).data, Some(json!({"partial":true})));
}

/// A daemon restart starts this sense again: that proves nothing about sending.
#[test]
fn a_send_failure_outlives_a_restart_until_a_receipt_or_a_later_message_disproves_it() {
    let refused = || {
        let body = json!({"status": 500, "message": "Message sent with an error. See attached message",
            "error": {"type": "iMessage Error", "message": "Message failed to send!"},
            "data": {"guid": "g", "error": 33}});
        ScriptedReply::Status(500, body.to_string())
    };
    let sent = ScriptedReply::Status(
        200,
        json!({"status": 200, "data": {"guid": "bb-1"}}).to_string(),
    );
    let (bb, posts) = start_scripted_bb(vec![refused(), refused(), sent, refused()]).unwrap();
    let staging = tempfile::tempdir().unwrap();
    let start = |token: &str| {
        let (host, connector) = MockHost::new(token, Limits::default(), true);
        let cfg = IMessageConfig::new(
            "127.0.0.1:0",
            &format!("http://{bb}"),
            "bb-pass",
            "hook-secret",
            staging.path().to_path_buf(),
        );
        let sense =
            IMessageSense::start(cfg, token, Arc::new(connector), Arc::new(NullSink)).unwrap();
        assert!(sense.client().wait_connected(PATIENCE));
        let listen = sense.local_addr().unwrap();
        (host, sense, listen)
    };

    let expect_refusal = |host: &MockHost, sense: &IMessageSense, id| {
        let err = send_outbound(host, sense, &posts, id, &format!("k-{id}"), "hi")
            .unwrap()
            .unwrap_err();
        assert_eq!(err.code, code::UNCONFIRMED, "send {id}: {err}");
        assert!(
            err.message.contains("(Messages error 33)"),
            "send {id}: {err}"
        );
    };
    let (host, sense, _) = start("tok-1");
    for id in [1, 2] {
        expect_refusal(&host, &sense, id);
    }
    // Run catch-up's first query between sends without waiting for its background timer.
    let query = sense_imessage::BlueBubblesApi::new(sense_imessage::BlueBubblesConfig {
        base_url: format!("http://{bb}"),
        password: "bb-pass".into(),
        allow_loopback_http: true,
        timeout: sense_imessage::DEFAULT_REQUEST_TIMEOUT,
    })
    .unwrap()
    .newest_row();
    sense.stop();

    let (host, sense, listen) = start("tok-2");
    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["consecutive_send_failures"], 2);
    let error = body["last_error"].as_str().unwrap();
    assert!(error.contains("(Messages error 33)"), "got: {error}");
    let sent = send_outbound(&host, &sense, &posts, 3, "k-3", "hi")
        .unwrap()
        .unwrap_or_else(|err| panic!("third send after restart refused: {err}"));
    assert_eq!(sent["external_message_id"], "bb-1");
    assert_eq!(query.unwrap(), None);
    assert_eq!(
        get_health(listen).unwrap().0,
        503,
        "accepted isn't delivered"
    );
    let delivered = json!({"dateDelivered": ouro_sense_sdk::now_ms() + 1});
    post_own(listen, "updated-message", "bb-1", delivered);
    assert_eq!(get_health(listen).unwrap().0, 200);
    sense.stop();

    let (host, sense, listen) = start("tok-3");
    let (_, body) = get_health(listen).unwrap();
    assert_eq!(body["consecutive_send_failures"], 0, "a receipt cleared it");
    expect_refusal(&host, &sense, 4);
    let failures = || get_health(listen).unwrap().1["consecutive_send_failures"].clone();
    let failed_at = get_health(listen).unwrap().1["last_failure_ms"]
        .as_u64()
        .unwrap();
    let receive = |guid: &str, sent_at: u64| {
        let body = json!({"type": "new-message", "data": {
            "guid": guid, "isFromMe": false, "chatGuid": "iMessage;-;+15550199",
            "handle": {"address": "+15550199"}, "text": "hello", "dateCreated": sent_at}});
        let answer = ureq::post(&format!("http://{listen}/webhook"))
            .set("X-BlueBubbles-Secret", "hook-secret")
            .send_string(&body.to_string())
            .unwrap();
        assert_eq!(answer.into_string().unwrap(), "ok");
    };
    receive("sent-before", failed_at - 1);
    assert_eq!(failures(), 1, "it was on its way before the failure");
    while ouro_sense_sdk::now_ms() <= failed_at {
        std::thread::sleep(Duration::from_millis(1));
    }
    receive("sent-after", failed_at + 1);
    assert_eq!(failures(), 0);
    sense.stop();
}

#[test]
fn an_unreadable_or_unwritable_failure_record_stops_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("send-health.json");
    std::fs::write(&path, "not json").unwrap();
    let health = SendHealth::kept_in(path);
    assert_eq!(health.snapshot().consecutive_send_failures, 0);

    // A file where its folder should be.
    let blocked = dir.path().join("blocked");
    std::fs::write(&blocked, "").unwrap();
    let health = SendHealth::kept_in(blocked.join("send-health.json"));
    health.record_failure(1, "refused");
    assert_eq!(health.snapshot().consecutive_send_failures, 1);
}

#[test]
fn send_health_never_leaks_passwords_or_tokens_in_last_error() {
    let password = "my-super-secret-bb-pass";
    let health = SendHealth::new();
    health.register_secret(password);
    health.record_failure(
        1000,
        "failed POST http://127.0.0.1:1234/api/v1/message/text?password=my-super-secret-bb-pass&token=tok_abc123 Authorization: Bearer secret_jwt_xyz",
    );
    let snap1 = health.snapshot();
    assert!(snap1.ok);
    assert_eq!(snap1.consecutive_send_failures, 1);
    let err1 = snap1.last_error.unwrap();
    assert!(!err1.contains(password), "leaked password: {err1}");
    assert!(!err1.contains("tok_abc123"), "leaked token: {err1}");
    assert!(!err1.contains("secret_jwt_xyz"), "leaked bearer: {err1}");
    assert!(err1.contains("[REDACTED]"));

    health.record_failure(2000, &format!("echoed {password} and secret=shhh"));
    let snap = health.snapshot();
    assert!(!snap.ok);
    assert_eq!(snap.consecutive_send_failures, 2);
    let err = snap.last_error.unwrap();
    assert!(!err.contains(password), "leaked password: {err}");
    assert!(!err.contains("shhh"), "leaked secret param: {err}");
    assert!(err.contains("[REDACTED]"));

    // Also verify end-to-end when BlueBubbles echoes password in a 500 JSON error body.
    let (bb_addr, posts) = start_scripted_bb(vec![
        ScriptedReply::Status(
            500,
            json!({
                "status": 500,
                "error": {
                    "message": format!("upstream failed for ?password={password}&token=leaked-tok with {password}")
                }
            })
            .to_string(),
        ),
        ScriptedReply::Status(
            500,
            json!({
                "status": 500,
                "error": {
                    "message": format!("upstream failed for ?password={password}&token=leaked-tok with {password}")
                }
            })
            .to_string(),
        ),
    ])
    .unwrap();
    let (host, connector) = MockHost::new("tok-bb-redact", Limits::default(), true);
    let staging = tempfile::tempdir().unwrap();
    let cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb_addr}"),
        password,
        "hook-secret",
        staging.path().to_path_buf(),
    );
    let sense = IMessageSense::start(
        cfg,
        "tok-bb-redact",
        Arc::new(connector),
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    let listen = sense.local_addr().unwrap();

    let e1 = send_outbound(&host, &sense, &posts, 301, "red-1", "hi")
        .unwrap()
        .unwrap_err();
    assert!(!e1.message.contains(password));
    assert!(!e1.message.contains("leaked-tok"));
    let e2 = send_outbound(&host, &sense, &posts, 302, "red-2", "hi again")
        .unwrap()
        .unwrap_err();
    assert!(!e2.message.contains(password));
    assert!(!e2.message.contains("leaked-tok"));

    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 503);
    let health_err = body["last_error"].as_str().unwrap();
    assert!(!health_err.contains(password));
    assert!(!health_err.contains("leaked-tok"));
    assert!(health_err.contains("[REDACTED]"));

    sense.stop();
}

#[test]
fn imessage_typing_keepalive_cleans_up_on_reply_stream_expiry_and_disconnect() {
    use ouro_sense_sdk::{SenseHandler, TypingParams, TypingState};
    use sense_imessage::{
        BlueBubblesApi, BlueBubblesConfig, IMessageHandler, OutboundConfig, ShutdownSignal,
    };

    type MethodCallLog = Arc<Mutex<Vec<(String, String)>>>;
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let bb_addr = server.server_addr().to_ip().unwrap();
    let calls: MethodCallLog = Arc::new(Mutex::new(Vec::new()));
    let calls_bg = Arc::clone(&calls);
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let method = req.method().to_string();
            let url = req.url().to_string();
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            calls_bg
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((method, url.clone()));
            let reply = if url.starts_with("/api/v1/message/text") {
                json!({"status": 200, "data": {"guid": "bb-msg-1"}}).to_string()
            } else {
                json!({"status": 200}).to_string()
            };
            let _ = req.respond(tiny_http::Response::from_string(reply));
        }
    });

    let api = Arc::new(
        BlueBubblesApi::new(BlueBubblesConfig {
            base_url: format!("http://{bb_addr}"),
            password: "pass".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        })
        .unwrap(),
    );
    let handler = IMessageHandler::new(
        api,
        OutboundConfig {
            typing_refresh_ms: 4_000,
            typing_max_ms: 120_000,
            ..OutboundConfig::default()
        },
        Arc::new(NullSink),
        Arc::new(ShutdownSignal::default()),
    );
    let chat = "iMessage;-;+15550177777";
    let tp = |state| TypingParams {
        meta: ouro_sense_sdk::HostMeta {
            nonce: "n".into(),
            seq: 1,
        },
        transport: "imessage".into(),
        conversation_id: chat.into(),
        thread_id: None,
        state,
    };
    let count_typing = |m: &str| {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, url)| method == m && url.contains("/typing"))
            .count()
    };

    // 1. Start typing, refresh via tick, then reply -> automatically stops typing with DELETE.
    handler.typing(tp(TypingState::Start));
    assert_eq!(count_typing("POST"), 1);
    let now = ouro_sense_sdk::now_ms();
    handler.tick(now + 4_500);
    assert_eq!(count_typing("POST"), 2);
    handler
        .outbound(OutboundParams {
            in_reply_to: None,
            meta: ouro_sense_sdk::HostMeta {
                nonce: "n".into(),
                seq: 2,
            },
            idempotency_key: "reply-clears-typing".into(),
            transport: "imessage".into(),
            conversation_id: chat.into(),
            thread_id: None,
            kind: OutboundKind::Message,
            stream_id: None,
            text: "Done!".into(),
            composed_ui: None,
            attachments: vec![],
        })
        .unwrap();
    assert_eq!(count_typing("DELETE"), 1);
    handler.tick(now + 12_000);
    assert_eq!(count_typing("POST"), 2, "no further typing after reply");

    // 2. Expiry past typing_max_ms sends DELETE .../typing cleanly.
    handler.typing(tp(TypingState::Start));
    let start_ts = ouro_sense_sdk::now_ms();
    assert_eq!(count_typing("POST"), 3);
    handler.tick(start_ts + 125_000);
    assert_eq!(count_typing("DELETE"), 2, "expired typing must send DELETE");

    // 3. A paused agent still answers, so it still shows that it is typing.
    handler.pause(true);
    handler.typing(tp(TypingState::Start));
    assert_eq!(count_typing("POST"), 4);
    handler.typing(tp(TypingState::Stop));
    assert_eq!(count_typing("DELETE"), 3);
    handler.pause(false);

    // 4. End-to-end disconnect cleanup: dropping the host connection triggers DELETE .../typing via upkeep.
    let (host, connector) = MockHost::new("tok-bb-dc", Limits::default(), true);
    let connector_handle = connector.share();
    let staging = tempfile::tempdir().unwrap();
    let mut cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb_addr}"),
        "pass",
        "hook",
        staging.path().to_path_buf(),
    );
    cfg.outbound.typing_refresh_ms = 500;
    let sense =
        IMessageSense::start(cfg, "tok-bb-dc", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(PATIENCE));

    let deletes_before = count_typing("DELETE");
    let posts_before = count_typing("POST");
    assert!(host.push(method::TYPING, &tp(TypingState::Start), None));
    for _ in 0..120 {
        if count_typing("POST") > posts_before {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(count_typing("POST") > posts_before);

    MockHost::refuse_next(&connector_handle, 99);
    host.drop_connection();
    for _ in 0..100 {
        if count_typing("DELETE") > deletes_before {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        count_typing("DELETE") > deletes_before,
        "host disconnect must trigger DELETE /typing"
    );
    sense.stop();
}

#[test]
fn a_paragraph_right_after_a_list_keeps_its_line_break() {
    let text = "- a stale fact\n- a relay that lost the lead's answers\nYou've been the one catching our mistakes.";
    assert_eq!(sense_imessage::format_for_imessage(text), text);
}

#[test]
fn imessage_mobile_formatting_cleans_markdown_and_never_splits_urls() {
    use sense_imessage::{chunk_imessage, format_for_imessage};

    let md = "\
### Deploy Summary
**Status**: *green* on `prod_east_1` (2 * 3 * 4 checks)
See [Release PR #42](https://github.com/ourostack/ouroboros/pull/42) for details.

| Env | Result |
|---|---|
| prod | **ok** |

```rust
let raw_stars = \"**keep inside code**\";
```";

    let formatted = format_for_imessage(md);
    assert!(
        !formatted.contains("**Status**")
            && !formatted.contains("**ok**")
            && !formatted.contains("###")
            && !formatted.contains("```"),
        "ugly markdown markers leaked into iMessage text:\n{formatted}"
    );
    assert!(formatted.contains("Deploy Summary"));
    assert!(formatted.contains("Status: green on prod_east_1 (2 * 3 * 4 checks)"));
    assert!(
        formatted.contains("Release PR #42 (https://github.com/ourostack/ouroboros/pull/42)"),
        "markdown link should format cleanly for mobile tapping:\n{formatted}"
    );
    assert!(formatted.contains("- Env: prod, Result: ok"));
    assert!(
        formatted.contains("let raw_stars = \"**keep inside code**\";"),
        "code body should be preserved verbatim:\n{formatted}"
    );

    let url = "https://example.com/very/long/path/to/report?id=1234567890";
    let long = format!("Please review this link right now: {url} and reply when ready.");
    let chunks = chunk_imessage(&long, 60);
    assert!(
        chunks.iter().any(|c| c.contains(url)),
        "URL was split across chunks: {chunks:?}"
    );
}

#[test]
fn imessage_attachments_stage_with_magic_mime_and_deliver_or_note_outbound() {
    use ouro_sense_sdk::AttachmentRef;

    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let bb_addr = server.server_addr().to_ip().unwrap();
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_bg = Arc::clone(&seen);
    let posts = Posts::default();
    let probe = posts.clone();
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let responded = probe.received(&req, None);
            let url = req.url().to_string();
            let mut body = Vec::new();
            let _ = req.as_reader().read_to_end(&mut body);
            let body_lossy = String::from_utf8_lossy(&body).into_owned();
            seen_bg
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((url.clone(), body_lossy));
            if url.starts_with("/api/v1/attachment/att-png/download") {
                let _ = req.respond(tiny_http::Response::from_data(
                    b"\x89PNG\r\n\x1a\nimg".to_vec(),
                ));
            } else if url.starts_with("/api/v1/attachment/att-bad/download") {
                let _ = req.respond(
                    tiny_http::Response::from_string(r#"{"message":"not found"}"#)
                        .with_status_code(404),
                );
            } else if url.starts_with("/api/v1/message/attachment") {
                responded(req.respond(tiny_http::Response::from_string(
                    json!({"status": 200, "data": {"guid": "bb-att-sent-1"}}).to_string(),
                )));
            } else {
                responded(req.respond(tiny_http::Response::from_string(
                    json!({"status": 200, "data": {"guid": "bb-txt-sent-1"}}).to_string(),
                )));
            }
        }
    });

    let (host, connector) = MockHost::new("tok-bb-att", Limits::default(), true);
    let staging = tempfile::tempdir().unwrap();
    let mut cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb_addr}"),
        "bb-pass",
        "hook-secret",
        staging.path().to_path_buf(),
    );
    cfg.outbound.verdict_wait = Duration::ZERO;
    let sense =
        IMessageSense::start(cfg, "tok-bb-att", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    let listen = sense.local_addr().unwrap();

    // 1. Inbound photo with Apple's `\u{fffc}` text and generic `application/octet-stream` MIME
    //    gets `\u{fffc}` stripped and real `image/png` MIME sniffed from magic bytes!
    let inbound_payload = json!({
        "type": "new-message",
        "data": {
            "guid": "msg-att-1",
            "isFromMe": false,
            "chatGuid": "iMessage;-;+15550188888",
            "handle": {"address": "+15550188888"},
            "text": "\u{fffc}check this",
            "attachments": [
                {"guid": "att-png", "mimeType": "application/octet-stream", "totalBytes": 11, "transferName": "shot.png"},
                {"guid": "att-bad", "mimeType": "image/jpeg", "totalBytes": 100, "transferName": "missing.jpg"}
            ]
        }
    });
    let resp = ureq::post(&format!("http://{listen}/webhook"))
        .set("X-BlueBubbles-Secret", "hook-secret")
        .send_string(&inbound_payload.to_string())
        .unwrap();
    assert_eq!(resp.status(), 200);
    let Frame::Request { params, .. } = host
        .next_method(method::INBOUND)
        .expect("inbound attachment event")
    else {
        panic!("expected request");
    };
    assert_eq!(params["content_blocks"][0]["text"], "check this");
    let atts = params["attachments"].as_array().unwrap();
    assert_eq!(
        atts.len(),
        1,
        "failed download must not forward unbacked slot"
    );
    assert_eq!(atts[0]["mime"], "image/png");
    assert!(std::path::Path::new(atts[0]["path"].as_str().unwrap()).is_file());
    let errs = params["transport_meta"]["attachment_errors"]
        .as_array()
        .unwrap();
    assert_eq!(errs.len(), 1);

    // 2. Outbound message with a real local file uploads via `/api/v1/message/attachment`, and an
    //    unbacked attachment (no path) is noted in text rather than silently dropped.
    let local_file = staging.path().join("out.png");
    std::fs::write(&local_file, b"\x89PNG\r\n\x1a\nout").unwrap();
    let out = OutboundParams {
        meta: host.meta(),
        idempotency_key: "out-att-1".into(),
        transport: "imessage".into(),
        conversation_id: "iMessage;-;+15550188888".into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "Here is the chart".into(),
        composed_ui: None,
        attachments: vec![
            AttachmentRef {
                handle: "attachment:imessage:local-1".into(),
                mime: "image/png".into(),
                bytes: 11,
                name: Some("chart.png".into()),
                path: Some(local_file.to_string_lossy().into_owned()),
            },
            AttachmentRef {
                handle: "attachment:imessage:missing-2".into(),
                mime: "application/pdf".into(),
                bytes: 42,
                name: Some("brief.pdf".into()),
                path: None,
            },
        ],
    };
    let attempt = posts.push(&host, &sense, 401, method::OUTBOUND, &out, None);
    // The very next frame, heartbeats aside, has to be the receipt.
    match host.next() {
        Some(Frame::Response {
            id: 401,
            outcome: Ok(_),
        }) => {}
        Some(Frame::Response {
            id,
            outcome: Err(error),
        }) => panic!(
            "expected attachment success 401, got RPC error {} for {id}",
            error.code
        ),
        Some(Frame::Response { id, outcome: Ok(_) }) => {
            panic!("expected attachment success 401, got success for {id}")
        }
        Some(Frame::Request { id, .. }) => {
            panic!("expected attachment success 401, got request {id}")
        }
        Some(Frame::Notification { .. }) => {
            panic!("expected attachment success 401, got a notification")
        }
        None => panic!("attachment: {}", attempt.missing()),
    }
    let recorded = seen.lock().unwrap();
    assert!(
        recorded
            .iter()
            .any(|(u, b)| u.starts_with("/api/v1/message/attachment") && b.contains("chart.png")),
        "local attachment must upload to /api/v1/message/attachment"
    );
    assert!(
        recorded
            .iter()
            .any(|(u, b)| u.starts_with("/api/v1/message/text")
                && b.contains("Here is the chart")
                && b.contains("brief.pdf")
                && b.contains("not delivered")),
        "the original message must include the missing attachment notice"
    );

    sense.stop();
}

#[test]
fn legacy_bluebubbles_webhook_path_and_ourowebhook_query_dispatches_inbound() {
    let (bb_addr, _bb_calls, _) = start_mock_bb().unwrap();
    let (host, connector) = MockHost::new("tok-bb-legacy", Limits::default(), true);
    let staging = tempfile::tempdir().unwrap();
    let cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb_addr}"),
        "bb-server-pass",
        "legacy-hook-secret",
        staging.path().to_path_buf(),
    );
    let sense = IMessageSense::start(
        cfg,
        "tok-bb-legacy",
        Arc::new(connector),
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    let listen = sense.local_addr().unwrap();

    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true);
    assert_eq!(body["rejected_webhooks"], 0);
    assert!(body["last_inbound_ms"].is_null());
    assert!(body.get("last_webhook_rejection").is_none());

    let payload = json!({
        "type": "new-message",
        "data": {
            "guid": "msg-legacy-1",
            "isFromMe": false,
            "chatGuid": "iMessage;-;+15550123456",
            "handle": {"address": "+15550123456"},
            "text": "hello via legacy bluebubbles webhook"
        }
    });
    let resp = ureq::post(&format!(
        "http://{listen}/bluebubbles-webhook?password=bb-server-pass&ouroWebhook=legacy-hook-secret"
    ))
    .send_string(&payload.to_string())
    .unwrap();
    assert_eq!(resp.status(), 200);

    let frame = host
        .next_method(method::INBOUND)
        .expect("legacy webhook inbound frame should reach host");
    let Frame::Request { params, .. } = frame else {
        panic!("expected request frame");
    };
    assert_eq!(params["transport"], "imessage");
    assert_eq!(params["conversation_id"], "iMessage;-;+15550123456");
    assert_eq!(params["sender_external_id"], "+15550123456");
    assert_eq!(
        params["content_blocks"][0]["text"],
        "hello via legacy bluebubbles webhook"
    );

    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true);
    assert_eq!(body["rejected_webhooks"], 0);
    assert!(body["last_inbound_ms"].as_u64().unwrap_or(0) > 0);
    assert!(body.get("last_webhook_rejection").is_none());

    sense.stop();
}

#[test]
fn rejected_webhooks_increment_health_counter_and_redact_secrets() {
    let (bb_addr, _bb_calls, _) = start_mock_bb().unwrap();
    let (_host, connector) = MockHost::new("tok-bb-rej", Limits::default(), true);
    let staging = tempfile::tempdir().unwrap();
    let bb_password = "super-secret-bb-password-xyz";
    let hook_secret = "super-secret-webhook-token-abc";
    let cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb_addr}"),
        bb_password,
        hook_secret,
        staging.path().to_path_buf(),
    );
    let sense =
        IMessageSense::start(cfg, "tok-bb-rej", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    let listen = sense.local_addr().unwrap();

    // 1. 404 on unknown path with query secrets increments rejected_webhooks and leaks nothing.
    let res_404 = ureq::post(&format!(
        "http://{listen}/wrong-path?password={bb_password}&secret=wrong-qs-secret&ouroWebhook=wrong-legacy-secret"
    ))
    .send_string("{}");
    assert!(matches!(res_404, Err(ureq::Error::Status(404, _))));

    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true);
    assert_eq!(body["rejected_webhooks"], 1);
    assert_eq!(body["last_webhook_rejection"]["status"], 404);
    assert_eq!(body["last_webhook_rejection"]["path"], "/wrong-path");
    assert_eq!(
        body["last_webhook_rejection"]["reason"],
        "unknown webhook path"
    );
    assert!(
        body["last_webhook_rejection"]["at_ms"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );
    let body_str = body.to_string();
    assert!(!body_str.contains(bb_password));
    assert!(!body_str.contains(hook_secret));
    assert!(!body_str.contains("wrong-qs-secret"));
    assert!(!body_str.contains("wrong-legacy-secret"));

    // 2. 401 on wrong secret via legacy query param increments rejected_webhooks and leaks nothing.
    let res_401 = ureq::post(&format!(
        "http://{listen}/bluebubbles-webhook?password={bb_password}&ouroWebhook=wrong-legacy-401"
    ))
    .send_string("{}");
    assert!(matches!(res_401, Err(ureq::Error::Status(401, _))));

    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true);
    assert_eq!(body["rejected_webhooks"], 2);
    assert_eq!(body["last_webhook_rejection"]["status"], 401);
    assert_eq!(
        body["last_webhook_rejection"]["path"],
        "/bluebubbles-webhook"
    );
    assert_eq!(
        body["last_webhook_rejection"]["reason"],
        "invalid webhook secret"
    );
    let body_str = body.to_string();
    assert!(!body_str.contains(bb_password));
    assert!(!body_str.contains("wrong-legacy-401"));

    // Without a secret, only the shape of a BlueBubbles event tells it from another program's.
    let event = r#"{"type":"new-message","data":{}}"#;

    // 3. 404 when a registered secret appears directly inside the path segment still redacts it.
    let res_path_secret =
        ureq::post(&format!("http://{listen}/wrong/{hook_secret}")).send_string(event);
    assert!(matches!(res_path_secret, Err(ureq::Error::Status(404, _))));

    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true);
    assert_eq!(body["rejected_webhooks"], 3);
    assert_eq!(body["last_webhook_rejection"]["status"], 404);
    assert_eq!(body["last_webhook_rejection"]["path"], "/wrong/[REDACTED]");
    assert!(!body.to_string().contains(hook_secret));

    // 4. 401 when no secret is presented reports missing webhook secret.
    let res_missing = ureq::post(&format!("http://{listen}/webhook")).send_string(event);
    assert!(matches!(res_missing, Err(ureq::Error::Status(401, _))));

    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true);
    assert_eq!(body["rejected_webhooks"], 4);
    assert_eq!(body["last_webhook_rejection"]["status"], 401);
    assert_eq!(body["last_webhook_rejection"]["path"], "/webhook");
    assert_eq!(
        body["last_webhook_rejection"]["reason"],
        "missing webhook secret"
    );

    sense.stop();
}

#[test]
fn replies_go_out_whole_while_typing_shows_the_agent_is_working() {
    let caps = sense_imessage::capabilities();
    assert!(
        !caps.streaming_edits,
        "no live edits that could leave a reply cut off"
    );
    assert!(caps.typing && caps.threading && caps.reactions);
}

/// A BlueBubbles stand-in whose text sends succeed and whose edits answer with `edit_codes` in
/// turn (then 200). Records the path and body of every call.
fn start_edit_bb(edit_codes: Vec<u16>) -> std::io::Result<(std::net::SocketAddr, CallLog)> {
    let server = tiny_http::Server::http("127.0.0.1:0").map_err(std::io::Error::other)?;
    let addr = server
        .server_addr()
        .to_ip()
        .ok_or_else(|| std::io::Error::other("no ip"))?;
    let calls: CallLog = Arc::default();
    let log = Arc::clone(&calls);
    let edits = Arc::new(Mutex::new(VecDeque::from(edit_codes)));
    std::thread::spawn(move || {
        let mut ids = 1..;
        for mut req in server.incoming_requests() {
            let url = req.url().to_string();
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            let path = url.split('?').next().unwrap_or_default().to_string();
            log.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((
                    path.clone(),
                    serde_json::from_str(&body).unwrap_or(Value::Null),
                ));
            let (status, reply) = if path.ends_with("/edit") {
                let status = edits
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .pop_front()
                    .unwrap_or(200);
                (status, json!({"status": status, "message": "edit refused"}))
            } else {
                let guid = ids.next().map(|n| format!("bb-stream-{n}"));
                (200, json!({"status": 200, "data": {"guid": guid}}))
            };
            let _ = req.respond(
                tiny_http::Response::from_string(reply.to_string())
                    .with_status_code(tiny_http::StatusCode(status)),
            );
        }
    });
    Ok((addr, calls))
}

fn stream_handler(addr: std::net::SocketAddr) -> Result<sense_imessage::IMessageHandler, String> {
    use sense_imessage::{BlueBubblesApi, BlueBubblesConfig, IMessageHandler, OutboundConfig};
    let api = BlueBubblesApi::new(BlueBubblesConfig {
        base_url: format!("http://{addr}"),
        password: "pass".into(),
        allow_loopback_http: true,
        timeout: Duration::from_secs(5),
    })?;
    let mut cfg = OutboundConfig {
        verdict_wait: Duration::ZERO,
        ..OutboundConfig::default()
    };
    cfg.throttle.min_interval_ms = 0;
    cfg.throttle.min_delta_chars = 1;
    Ok(IMessageHandler::new(
        Arc::new(api),
        cfg,
        Arc::new(NullSink),
        Arc::new(sense_imessage::ShutdownSignal::default()),
    ))
}

fn stream_frame(kind: OutboundKind, key: &str, text: &str) -> OutboundParams {
    OutboundParams {
        in_reply_to: None,
        meta: ouro_sense_sdk::HostMeta {
            nonce: "n".into(),
            seq: 1,
        },
        idempotency_key: key.into(),
        transport: "imessage".into(),
        conversation_id: "iMessage;-;chat-stream".into(),
        thread_id: None,
        kind,
        stream_id: Some("s-turn-1".into()),
        text: text.into(),
        composed_ui: None,
        attachments: vec![],
    }
}

fn count_calls(calls: &CallLog, suffix: &str) -> usize {
    calls
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|(path, _)| path.ends_with(suffix))
        .count()
}

#[test]
fn a_final_edit_that_keeps_failing_is_retried_a_bounded_number_of_times_then_dropped() {
    use ouro_sense_sdk::SenseHandler;
    use sense_imessage::outbound::{FLUSH_RETRY_BASE_MS, MAX_FLUSH_ATTEMPTS};
    let (addr, calls) = start_edit_bb(vec![500; 16]).unwrap();
    let handler = stream_handler(addr).unwrap();
    let full = "Here is the whole answer, every sentence of it.";
    handler
        .outbound(stream_frame(
            OutboundKind::StreamStart,
            "stream:1",
            "Here is",
        ))
        .unwrap();
    // A mid-stream edit fails once; later updates stop editing instead of stalling the turn.
    assert!(
        handler
            .outbound(stream_frame(
                OutboundKind::StreamUpdate,
                "stream:2",
                "Here is the"
            ))
            .is_err()
    );
    handler
        .outbound(stream_frame(
            OutboundKind::StreamUpdate,
            "stream:3",
            "Here is the whole",
        ))
        .unwrap();
    assert_eq!(count_calls(&calls, "/edit"), 1);

    // Read the clock before the final, so the first tick falls inside its backoff however
    // slowly the failing edit returns.
    let t0 = ouro_sense_sdk::now_ms();
    assert!(
        handler
            .outbound(stream_frame(
                OutboundKind::StreamFinal,
                "out:turn-1:1",
                full
            ))
            .is_err()
    );
    handler.tick(t0);
    assert_eq!(
        count_calls(&calls, "/edit"),
        2,
        "no retry before the backoff"
    );
    let mut t = t0;
    for _ in 1..MAX_FLUSH_ATTEMPTS {
        t += FLUSH_RETRY_BASE_MS << MAX_FLUSH_ATTEMPTS;
        handler.tick(t);
    }
    let edits = count_calls(&calls, "/edit");
    assert_eq!(edits, 1 + MAX_FLUSH_ATTEMPTS as usize);
    for step in 1..=5 {
        handler.tick(t + step * 60_000);
    }
    assert_eq!(
        count_calls(&calls, "/edit"),
        edits,
        "a dropped stream is never retried"
    );
    let health = handler.send_health().snapshot();
    assert!(!health.ok, "failing edits count as broken delivery");
    assert_eq!(health.consecutive_send_failures, edits as u32);

    // The host's same-key retry of the final now sends the whole text as a new message.
    let texts_before = count_calls(&calls, "/message/text");
    handler
        .outbound(stream_frame(
            OutboundKind::StreamFinal,
            "out:turn-1:1",
            full,
        ))
        .unwrap();
    assert_eq!(count_calls(&calls, "/message/text"), texts_before + 1);
    let last = calls.lock().unwrap().last().cloned().unwrap();
    assert!(last.0.ends_with("/message/text"));
    assert_eq!(last.1["message"], full);
}

#[test]
fn a_final_edit_that_lands_on_retry_answers_the_hosts_same_key_retry() {
    use ouro_sense_sdk::SenseHandler;
    let (addr, calls) = start_edit_bb(vec![500]).unwrap();
    let handler = stream_handler(addr).unwrap();
    handler
        .outbound(stream_frame(OutboundKind::StreamStart, "stream:1", "Part"))
        .unwrap();
    let full = "Partly cloudy, then the whole forecast.";
    assert!(
        handler
            .outbound(stream_frame(
                OutboundKind::StreamFinal,
                "out:turn-1:1",
                full
            ))
            .is_err()
    );
    assert_eq!(
        handler.send_health().snapshot().consecutive_send_failures,
        1
    );
    handler.tick(ouro_sense_sdk::now_ms() + 60_000);
    let edits = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path.ends_with("/edit"))
        .map(|(_, body)| body["editedMessage"].clone())
        .collect::<Vec<_>>();
    assert_eq!(edits, vec![json!(full), json!(full)]);
    assert!(
        handler.send_health().snapshot().ok,
        "a landed edit heals health"
    );

    let before = calls.lock().unwrap().len();
    let receipt = handler
        .outbound(stream_frame(
            OutboundKind::StreamFinal,
            "out:turn-1:1",
            full,
        ))
        .unwrap();
    assert_eq!(receipt.external_message_id, "bb-stream-1");
    assert_eq!(calls.lock().unwrap().len(), before, "nothing is sent twice");
}

/// Records what the webhook forwards to the host.
#[derive(Default)]
struct Forwarded(Mutex<Vec<ouro_sense_sdk::InboundParams>>);

impl sense_imessage::InboundSink for Forwarded {
    fn send_inbound(
        &self,
        params: &ouro_sense_sdk::InboundParams,
    ) -> Result<ouro_sense_sdk::InboundAck, ouro_sense_sdk::ClientError> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(params.clone());
        Ok(ouro_sense_sdk::InboundAck {
            accepted: true,
            duplicate: false,
            seq: None,
        })
    }
}

#[test]
fn the_agents_own_group_text_is_not_a_message_to_it_even_when_marked_as_someone_elses() {
    use sense_imessage::{BlueBubblesApi, BlueBubblesConfig};
    use sense_imessage::{Webhook, WebhookConfig};

    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let data = if req.url().starts_with("/api/v1/icloud/account?") {
                json!({
                    "apple_id": "Ada@Example.com", "active_alias": "+15550100000",
                    "vetted_aliases": [{"Alias": "ada@work.example", "Status": 3}],
                })
            } else {
                json!({"participants": []})
            };
            let body = json!({"status": 200, "data": data}).to_string();
            let _ = req.respond(tiny_http::Response::from_string(body));
        }
    });
    let api = BlueBubblesApi::new(BlueBubblesConfig {
        base_url: format!("http://{addr}"),
        password: "bb-pass".into(),
        allow_loopback_http: true,
        timeout: Duration::from_secs(5),
    });
    let sink = Arc::new(Forwarded::default());
    let staging = tempfile::tempdir().unwrap();
    let webhook = Webhook::new(
        WebhookConfig {
            secret: "s".into(),
            staging_dir: staging.path().to_path_buf(),
            max_attachment_bytes: 1024,
        },
        Arc::new(api.unwrap()),
        Arc::clone(&sink) as Arc<dyn sense_imessage::InboundSink>,
        Arc::new(ouro_sense_sdk::MemorySink::default()),
    );
    let group = "iMessage;+;trip";
    let own = ["ada@example.com", "+1 (555) 010-0000", "ada@work.example"];
    let posts = own.map(|from| (from, group)).into_iter().chain([
        ("+15550100289", group),
        ("+15550100000", "iMessage;-;+15550100000"),
    ]);
    for (n, (from, chat)) in posts.enumerate() {
        let body = json!({"type": "new-message", "data": {
            "guid": format!("m{n}"), "text": from, "handle": {"address": from},
            "chats": [{"guid": chat}],
        }});
        let reply = webhook.handle(Some("s"), body.to_string().as_bytes());
        assert_eq!(reply.status, 200, "{from}: {}", reply.body);
    }
    let heard: Vec<String> = sink
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|m| m.idempotency_key.clone())
        .collect();
    assert_eq!(heard.len(), 2, "{heard:?}");
    assert!(
        heard[0].contains("m3") && heard[1].contains("m4"),
        "{heard:?}"
    );
}

#[test]
fn a_group_webhook_without_members_is_filled_in_from_bluebubbles_once_and_fails_open() {
    use sense_imessage::{BlueBubblesApi, BlueBubblesConfig};
    use sense_imessage::{Webhook, WebhookConfig};

    // BlueBubbles answers the trip chat's lookup and fails every other chat's.
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let lookups: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = Arc::clone(&lookups);
    let members = Arc::new(Mutex::new(vec![
        json!({"address":"+1 (555) 010-0289"}),
        json!({"address":"+15550102204"}),
    ]));
    let current = Arc::clone(&members);
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let url = req.url().to_string();
            if url.starts_with("/api/v1/chat/") {
                seen.lock().unwrap().push(url.clone());
            }
            let trip = url.starts_with("/api/v1/chat/any%3B%2B%3Btrip?");
            let (status, body) = if trip && !current.lock().unwrap().is_empty() {
                let data = json!({"displayName": "Trip", "participants": *current.lock().unwrap()});
                (200, json!({"status": 200, "data": data}))
            } else {
                (500, json!({"status": 500, "error": {"message": "boom"}}))
            };
            let reply = tiny_http::Response::from_string(body.to_string())
                .with_status_code(tiny_http::StatusCode(status));
            let _ = req.respond(reply);
        }
    });
    let api = Arc::new(
        BlueBubblesApi::new(BlueBubblesConfig {
            base_url: format!("http://{addr}"),
            password: "bb-pass".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        })
        .unwrap(),
    );
    let telemetry = Arc::new(ouro_sense_sdk::MemorySink::default());
    let sink = Arc::new(Forwarded::default());
    let staging = tempfile::tempdir().unwrap();
    let webhook = Webhook::new(
        WebhookConfig {
            secret: "s".into(),
            staging_dir: staging.path().to_path_buf(),
            max_attachment_bytes: 1024,
        },
        api,
        Arc::clone(&sink) as Arc<dyn sense_imessage::InboundSink>,
        Arc::clone(&telemetry) as Arc<dyn ouro_sense_sdk::TelemetrySink>,
    );
    let post = |guid: &str, chat: &str| {
        let body = json!({"type": "new-message", "data": {
            "guid": guid, "isFromMe": false, "text": "hi",
            "handle": {"address": "+15550100289"},
            "chats": [{"guid": chat, "participants": []}],
        }});
        webhook
            .handle(Some("s"), body.to_string().as_bytes())
            .status
    };

    assert_eq!(post("m1", "any;+;trip"), 200);
    // The next message still has no roster. The cache predates this new reader.
    members
        .lock()
        .unwrap()
        .push(json!({"address":"new@example.test"}));
    assert_eq!(post("m2", "any;+;trip"), 200);
    assert_eq!(
        post("m3", "any;+;down"),
        200,
        "a failed lookup never drops the message"
    );
    assert_eq!(post("m4", "iMessage;-;+15550100289"), 200);
    let changed = json!({"type": "new-message", "data": {
        "guid":"m5", "text":"hi", "handle":{"address":"+15550100289"},
        "chats":[{"guid":"any;+;trip", "participants": *members.lock().unwrap()}],
    }});
    assert_eq!(
        webhook
            .handle(Some("s"), changed.to_string().as_bytes())
            .status,
        200
    );

    let joined = json!({"type": "new-message", "data": {
        "guid":"m6", "text":"hi", "handle":{"address":"new@example.test"},
        "chats":[{"guid":"any;+;trip", "participants": []}],
    }});
    assert_eq!(
        webhook
            .handle(Some("s"), joined.to_string().as_bytes())
            .status,
        200
    );
    // A lookup that fails keeps the list there was, and whoever wrote is still in the group.
    members.lock().unwrap().clear();
    let unlisted = json!({"type": "new-message", "data": {
        "guid":"m7", "text":"hi", "handle":{"address":"later@example.test"},
        "chats":[{"guid":"any;+;trip", "participants": []}],
    }});
    assert_eq!(
        webhook
            .handle(Some("s"), unlisted.to_string().as_bytes())
            .status,
        200
    );

    let lookups = lookups.lock().unwrap().clone();
    assert_eq!(
        lookups.len(),
        4,
        "one lookup per group, cached until someone new writes: {lookups:?}"
    );
    assert!(lookups[0].contains("with=participants"), "{lookups:?}");
    let forwarded = sink.0.lock().unwrap().clone();
    let meta: Vec<&Value> = forwarded.iter().map(|p| &p.transport_meta).collect();
    for m in &meta[..2] {
        assert_eq!(m["participants"], json!(["+15550100289", "+15550102204"]));
        assert!(
            m.get("participant_count").is_none(),
            "hydration is not the event's roster"
        );
        assert_eq!(m["chat_name"], "Trip");
    }
    assert_eq!(meta[2]["is_group"], true);
    assert_eq!(meta[2]["participants"], json!([]));
    assert!(meta[2].get("chat_name").is_none());
    assert_eq!(meta[3]["is_group"], false);
    assert_eq!(meta[4]["participant_count"], 3);
    assert_eq!(meta[4]["participants"][2], "new@example.test");
    assert_eq!(meta[5]["participants"][2], "new@example.test");
    assert_eq!(
        meta[6]["participants"],
        json!([
            "+15550100289",
            "+15550102204",
            "new@example.test",
            "later@example.test"
        ])
    );
    let failed: Vec<_> = telemetry
        .events()
        .into_iter()
        .filter(|e| e.name == "chat_info_failed")
        .collect();
    assert_eq!(failed.len(), 2);
    let error = failed[0].attrs["error"].as_str().unwrap();
    assert!(
        error.contains("500") && !error.contains("bb-pass"),
        "{error}"
    );
}

#[test]
fn voice_notes_stage_as_audio_with_one_true_extension() {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let bb_addr = server.server_addr().to_ip().unwrap();
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            // The iPhone voice note's real head: an ISO media file of brand `M4A `.
            let url = req.url();
            let body: &[u8] = if url.starts_with("/api/v1/attachment/att-voice/") {
                b"\x00\x00\x00\x1cftypM4A \x00\x00\x00\x00voice"
            } else if url.starts_with("/api/v1/attachment/att-mp42/") {
                b"\x00\x00\x00\x1cftypmp42\x00\x00\x00\x00"
            } else {
                b"caff\x00\x01\x00\x00desc"
            };
            let _ = req.respond(tiny_http::Response::from_data(body.to_vec()));
        }
    });
    let (host, connector) = MockHost::new("tok-bb-voice", Limits::default(), true);
    let staging = tempfile::tempdir().unwrap();
    let cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb_addr}"),
        "bb-pass",
        "hook-secret",
        staging.path().to_path_buf(),
    );
    let sense =
        IMessageSense::start(cfg, "tok-bb-voice", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    let listen = sense.local_addr().unwrap();
    let payload = json!({
        "type": "new-message",
        "data": {
            "guid": "msg-voice-1",
            "isFromMe": false,
            "chatGuid": "iMessage;-;+15550188888",
            "handle": {"address": "+15550188888"},
            "text": "",
            "attachments": [
                {"guid": "att-voice", "mimeType": "audio/mpeg", "totalBytes": 21, "transferName": "Audio Message.mp3.mp3"},
                {"guid": "att-caf", "mimeType": "application/octet-stream", "totalBytes": 12},
                {"guid": "att-mp42", "mimeType": "audio/mp4", "totalBytes": 16, "transferName": "a-very-long-forwarded-voice-memo-name-that-goes-on-and-on-and-on-and-on.m4a"}
            ]
        }
    });
    let resp = ureq::post(&format!("http://{listen}/webhook"))
        .set("X-BlueBubbles-Secret", "hook-secret")
        .send_string(&payload.to_string())
        .unwrap();
    assert_eq!(resp.status(), 200);
    let Frame::Request { params, .. } = host
        .next_method(method::INBOUND)
        .expect("inbound voice note")
    else {
        panic!("expected request");
    };
    let atts = params["attachments"].as_array().unwrap();
    assert_eq!(atts.len(), 3, "{params}");
    assert_eq!(atts[0]["mime"], "audio/mp4");
    assert_eq!(atts[0]["name"], "Audio Message.m4a");
    let voice = atts[0]["path"].as_str().unwrap();
    assert!(voice.ends_with("-AudioMessage.m4a"), "{voice}");
    assert_eq!(
        std::fs::read(voice).unwrap(),
        b"\x00\x00\x00\x1cftypM4A \x00\x00\x00\x00voice"
    );
    assert_eq!(atts[1]["mime"], "audio/x-caf");
    assert_eq!(atts[1]["name"], "attachment.caf");
    assert!(
        atts[1]["path"]
            .as_str()
            .unwrap()
            .ends_with("-attachment.caf")
    );
}

/// The host goes on with the name it knows a chat by; Messages is asked with the one it last used,
/// also after a restart.
#[test]
fn messages_is_asked_with_its_own_name_for_a_chat() {
    use sense_imessage::{BlueBubblesApi, BlueBubblesConfig, Webhook, WebhookConfig};
    let (addr, calls, _) = start_mock_bb().unwrap();
    let kept = tempfile::tempdir().unwrap();
    let start = || {
        let cfg = BlueBubblesConfig {
            base_url: format!("http://{addr}"),
            password: "test".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        };
        let api = BlueBubblesApi::new(cfg).unwrap();
        Arc::new(api.with_chat_names(kept.path().join("chat-names.json")))
    };
    let (theirs, ours) = ("iMessage;-;+15550199", "any;-;+15550199");
    let said = || {
        let calls = calls.lock().unwrap();
        let last = calls
            .iter()
            .rfind(|(url, _)| url.starts_with("/api/v1/message/text"));
        last.unwrap().1["chatGuid"].clone()
    };
    let api = start();
    let text = sense_imessage::format::render_imessage("Hello", 1000).remove(0);
    api.send_text(ours, &text, None, "t1").unwrap();
    assert_eq!(said(), ours, "nothing heard yet");
    let webhook = Webhook::new(
        WebhookConfig {
            secret: "s".into(),
            staging_dir: kept.path().into(),
            max_attachment_bytes: 1024,
        },
        Arc::clone(&api),
        Arc::new(Forwarded::default()),
        Arc::new(NullSink),
    );
    let body = json!({"type": "new-message", "data": {
        "guid": "msg-in-1", "isFromMe": false, "text": "hi",
        "handle": {"address": "+15550199"}, "chats": [{"guid": theirs}],
    }});
    let heard = webhook.handle(Some("s"), body.to_string().as_bytes());
    assert_eq!(heard.status, 200);
    for api in [api, start()] {
        api.send_text(ours, &text, Some("msg-in-1"), "t2").unwrap();
        assert_eq!(said(), theirs);
        api.react(ours, "msg-in-1", "love").unwrap();
        api.set_typing(ours, true).unwrap();
        api.send_text("any;+;chat100", &text, None, "t3").unwrap();
        assert_eq!(said(), "any;+;chat100");
    }
    let calls = calls.lock().unwrap();
    let typed: Vec<_> = (calls.iter())
        .filter(|(url, _)| url.contains("/typing"))
        .collect();
    assert!(
        typed.len() == 2 && typed.iter().all(|(url, _)| url.contains("iMessage")),
        "{typed:?}"
    );
}

#[test]
fn an_app_message_without_its_archive_fetches_it_once_and_fails_open() {
    use sense_imessage::{BlueBubblesApi, BlueBubblesConfig};
    use sense_imessage::{Webhook, WebhookConfig};

    // BlueBubbles gives the Find My archive for `loc` and fails every other lookup.
    let fixture: Value =
        serde_json::from_str(include_str!("corpus/app-find-my-location.json")).unwrap();
    let archive = fixture["webhook"]["data"]["payloadData"].clone();
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let lookups: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = Arc::clone(&lookups);
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let url = req.url().to_string();
            seen.lock().unwrap().push(url.clone());
            let (status, body) = if url.starts_with("/api/v1/message/loc?") {
                (
                    200,
                    json!({"status": 200, "data": {"payloadData": archive}}),
                )
            } else {
                (500, json!({"status": 500, "error": {"message": "boom"}}))
            };
            let reply = tiny_http::Response::from_string(body.to_string())
                .with_status_code(tiny_http::StatusCode(status));
            let _ = req.respond(reply);
        }
    });
    let api = Arc::new(
        BlueBubblesApi::new(BlueBubblesConfig {
            base_url: format!("http://{addr}"),
            password: "bb-pass".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        })
        .unwrap(),
    );
    let telemetry = Arc::new(ouro_sense_sdk::MemorySink::default());
    let sink = Arc::new(Forwarded::default());
    let staging = tempfile::tempdir().unwrap();
    let webhook = Webhook::new(
        WebhookConfig {
            secret: "s".into(),
            staging_dir: staging.path().to_path_buf(),
            max_attachment_bytes: 1024,
        },
        api,
        Arc::clone(&sink) as Arc<dyn sense_imessage::InboundSink>,
        Arc::clone(&telemetry) as Arc<dyn ouro_sense_sdk::TelemetrySink>,
    );
    let post = |guid: &str, bundle: &str| {
        let body = json!({"type": "new-message", "data": {
            "guid": guid, "isFromMe": false, "text": "\u{fffd}",
            "handle": {"address": "+15550100"},
            "chats": [{"guid": "iMessage;-;+15550100"}],
            "balloonBundleId": bundle, "hasPayloadData": true,
        }});
        webhook
            .handle(Some("s"), body.to_string().as_bytes())
            .status
    };
    let find_my = "com.apple.messages.MSMessageExtensionBalloonPlugin:0000000000:com.apple.findmy.FindMyMessagesApp";
    assert_eq!(post("loc", find_my), 200);
    assert_eq!(post("gone", find_my), 200, "a failed lookup never drops it");
    assert_eq!(post("link", "com.apple.messages.URLBalloonProvider"), 200);

    let lookups = lookups.lock().unwrap().clone();
    assert_eq!(lookups.len(), 2, "app messages only: {lookups:?}");
    assert!(lookups[0].contains("with=payloadData"), "{lookups:?}");
    let texts: Vec<String> = sink
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|p| match &p.content_blocks[..] {
            [ouro_sense_sdk::ContentBlock::Text { text }] => text.clone(),
            other => format!("{other:?}"),
        })
        .collect();
    assert!(
        texts[0].starts_with("[shared location: 37.3347,-122.0090"),
        "{texts:?}"
    );
    assert_eq!(
        texts[1],
        "[com.apple.findmy.FindMyMessagesApp message: its contents can't be read here]"
    );
    assert_eq!(
        texts.len(),
        2,
        "a link preview's placeholder alone is no turn"
    );
    let failed: Vec<_> = telemetry
        .events()
        .into_iter()
        .filter(|e| e.name == "message_fetch_failed")
        .collect();
    assert_eq!(failed.len(), 1);
    assert!(
        !failed[0].attrs["error"]
            .as_str()
            .unwrap()
            .contains("bb-pass")
    );
}

#[test]
fn the_chat_shows_whether_the_agent_wrote_after_a_message() {
    use ouro_sense_sdk::SenseHandler;
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let data = json!([
                {"isFromMe": false, "dateCreated": 900},
                {"isFromMe": true, "dateCreated": 800, "associatedMessageGuid": "p:0/m1"},
                {"isFromMe": true, "dateCreated": 500},
            ]);
            let body = json!({"status": 200, "data": data}).to_string();
            let _ = req.respond(tiny_http::Response::from_string(body));
        }
    });
    let handler = stream_handler(addr).unwrap();
    let chat = "iMessage;-;+15550177777";
    assert!(handler.answered(chat, 400).unwrap());
    // Neither the person's own message nor a tapback is one.
    assert!(!handler.answered(chat, 500).unwrap());
}

#[test]
fn text_after_a_slow_or_failed_photo_reaches_the_host_while_it_downloads() {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let bb_addr = server.server_addr().to_ip().unwrap();
    // The slow photo's bytes come only once the test has seen the text after it.
    let (arrived, slow_photo) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let url = req.url().to_string();
            let _ = if url.starts_with("/api/v1/attachment/att-slow/") {
                let _ = slow_photo.recv();
                req.respond(tiny_http::Response::from_data(
                    b"\x89PNG\r\n\x1a\nimg".to_vec(),
                ))
            } else if url.starts_with("/api/v1/attachment/") {
                req.respond(tiny_http::Response::from_string("gone").with_status_code(404))
            } else {
                req.respond(tiny_http::Response::from_string(r#"{"status":200}"#))
            };
        }
    });
    let (host, connector) = MockHost::new("tok-slow", Limits::default(), true);
    let staging = tempfile::tempdir().unwrap();
    let mut cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb_addr}"),
        "bb-pass",
        "hook-secret",
        staging.path().to_path_buf(),
    );
    cfg.request_timeout = Duration::from_secs(60);
    let sense =
        IMessageSense::start(cfg, "tok-slow", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    let listen = sense.local_addr().unwrap();
    let post = move |guid: &str, text: &str, photo: Option<&str>| {
        let files: Vec<Value> = (photo.iter())
            .map(|photo| json!({"guid": photo, "mimeType": "image/png", "transferName": "a.png"}))
            .collect();
        let body = json!({"type": "new-message", "data": {
            "guid": guid, "isFromMe": false, "chatGuid": "iMessage;-;+15550199",
            "handle": {"address": "+15550199"}, "text": text, "attachments": files,
        }});
        let reply = ureq::post(&format!("http://{listen}/webhook"))
            .set("X-BlueBubbles-Secret", "hook-secret")
            .send_string(&body.to_string())
            .unwrap();
        reply.into_string().unwrap()
    };
    let next = || {
        let frame = host.next_method(method::INBOUND);
        let Some(Frame::Request { params, .. }) = frame else {
            panic!("expected an inbound message");
        };
        params
    };

    // A photo, the same one again, one already gone, and text after them.
    let slow = std::thread::spawn(move || post("photo-1", "", Some("att-slow")));
    std::thread::sleep(Duration::from_millis(100));
    let again = std::thread::spawn(move || post("photo-1", "", Some("att-slow")));
    std::thread::sleep(Duration::from_millis(100));
    let failed = std::thread::spawn(move || post("photo-2", "", Some("att-gone")));
    assert_eq!(post("text-1", "what do you think?", None), "ok");
    assert_eq!(next()["transport_meta"]["message_id"], "text-1");

    arrived.send(()).unwrap();
    let photo = next();
    assert_eq!(photo["transport_meta"]["message_id"], "photo-1");
    assert_eq!(photo["attachments"][0]["mime"], "image/png");
    let gone = next();
    assert_eq!(gone["transport_meta"]["message_id"], "photo-2");
    let errors = &gone["transport_meta"]["attachment_errors"];
    assert_eq!(errors[0]["name"], "a.png");
    assert_eq!(slow.join().unwrap(), "ok");
    assert_eq!(again.join().unwrap(), "duplicate");
    assert_eq!(failed.join().unwrap(), "ok");
}

/// A person can answer any part of a long streamed message, so its receipt names them all.
#[test]
fn a_streamed_message_that_ends_in_parts_names_each() {
    use ouro_sense_sdk::SenseHandler;
    let (addr, calls) = start_edit_bb(vec![]).unwrap();
    let handler = stream_handler(addr).unwrap();
    let send = |kind, key: &str, text: &str| handler.outbound(stream_frame(kind, key, text));
    send(OutboundKind::StreamStart, "stream:1", "Here is").unwrap();
    let long = "Here is a sentence of it. ".repeat(400);
    let receipt = send(OutboundKind::StreamFinal, "out:1", &long).unwrap();
    let texts = count_calls(&calls, "/message/text");
    assert!(texts > 1);
    assert_eq!(receipt.other_message_ids.len(), texts - 1);
}

/// BlueBubbles takes one chat's file slowly. A text to another chat goes out meanwhile.
#[test]
fn a_file_going_up_holds_up_no_other_chat() {
    let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
    let addr = server.server_addr().to_ip().unwrap();
    let (going, is_going) = mpsc::channel::<()>();
    let (release, released) = mpsc::channel::<()>();
    let released = Arc::new(Mutex::new(released));
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let (going, released) = (going.clone(), Arc::clone(&released));
            std::thread::spawn(move || {
                let _ = std::io::copy(req.as_reader(), &mut std::io::sink());
                let guid = if req.url().starts_with("/api/v1/message/attachment") {
                    let _ = going.send(());
                    let _ = released.lock().unwrap().recv();
                    "file-1"
                } else {
                    "text-1"
                };
                let body = json!({"status": 200, "data": {"guid": guid}}).to_string();
                let _ = req.respond(tiny_http::Response::from_string(body));
            });
        }
    });
    let staging = tempfile::tempdir().unwrap();
    let file = staging.path().join("note.txt");
    std::fs::write(&file, b"note").unwrap();
    let mut cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{addr}"),
        "password",
        "secret",
        staging.path().to_path_buf(),
    );
    cfg.outbound.verdict_wait = Duration::ZERO;
    let (host, connector) = MockHost::new("beside", Limits::default(), true);
    let sense =
        IMessageSense::start(cfg, "beside", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(PATIENCE));

    let mut upload = garden_reply("upload", Some(&file));
    upload.in_reply_to = None;
    upload.text.clear();
    assert!(host.push(method::OUTBOUND, &upload, Some(1)));
    is_going.recv_timeout(PATIENCE).unwrap();
    let mut text = garden_reply("text", None);
    text.in_reply_to = None;
    text.conversation_id = "meadow".into();
    assert!(host.push(method::OUTBOUND, &text, Some(2)));
    let meanwhile = host.next_response(2);
    release.send(()).unwrap();
    assert!(matches!(meanwhile, Some(Ok(_))), "{meanwhile:?}");
    let uploaded = host.next_response(1);
    assert!(matches!(uploaded, Some(Ok(_))), "{uploaded:?}");
    sense.stop();
}

/// Messages can't say who belongs. It does say who added whom to a group, by their rows.
#[test]
fn who_added_somebody_to_a_group_comes_from_its_newest_add() {
    use ouro_sense_sdk::{ActionName, ActionRequest, HostMeta, SenseHandler};
    let added = Arc::new(Mutex::new(Vec::<Value>::new()));
    let rows = Arc::clone(&added);
    let (addr, calls, _) = mock_with(move |path, ask| match path {
        "/api/v1/chat/orchard" => Some(json!({"status": 200, "data": {"participants": [
            {"originalROWID": 4, "address": "+15550100001"},
            {"originalROWID": 7, "address": "+15550100007"},
        ]}})),
        "/api/v1/message/query" => Some(target_page(ask, rows.lock().unwrap().clone())),
        _ => None,
    })
    .unwrap();
    let by = |who: &str| {
        let answer = stream_handler(addr)
            .unwrap()
            .execute_action(&ActionRequest {
                meta: HostMeta {
                    nonce: "n".into(),
                    seq: 1,
                },
                request_id: "who".into(),
                action: ActionName::PersonVouch,
                deadline: u64::MAX,
                args: json!({"conversation_id": "orchard", "sender": who}),
            });
        answer.result.map(|said| {
            assert_eq!(said["known"], false);
            said["added_by"].clone()
        })
    };
    let row = |mine: bool, whom: u64| {
        json!({"originalROWID": 90, "guid": "add", "otherHandle": whom, "isFromMe": mine,
               "handle": {"originalROWID": 4, "address": "+1 (555) 010-0001"}})
    };
    // There from the start, so nothing says who brought them.
    assert_eq!(by("+15550100007"), Some(Value::Null));
    *added.lock().unwrap() = vec![row(false, 7)];
    assert_eq!(by("+15550100007"), Some(json!("+15550100001")));
    let asked = calls.lock().unwrap().last().unwrap().1.clone();
    assert_eq!(asked["where"][0]["args"]["row"], 7);
    // The agent's own account added them: nobody else's word.
    *added.lock().unwrap() = vec![row(true, 7)];
    assert_eq!(by("+15550100007"), Some(Value::Null));
    // An answer about somebody else is none.
    *added.lock().unwrap() = vec![row(false, 4)];
    assert_eq!(by("+15550100007"), None);
    assert_eq!(by("+15550100009"), Some(Value::Null), "not in the group");
}

/// `place.people` asks BlueBubbles each time, and names nobody unless it can name them all.
#[test]
fn who_is_in_a_chat_is_asked_each_time_and_is_everybody_or_nobody() {
    use ouro_sense_sdk::{ActionName, ActionRequest, SenseHandler};
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let members = Arc::new(Mutex::new(json!([])));
    let current = Arc::clone(&members);
    let account = Arc::new(Mutex::new(json!({"active_alias": "+15550100000"})));
    let signed_in = Arc::clone(&account);
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let data = json!({"participants": *current.lock().unwrap()});
            let there = req.url().starts_with("/api/v1/chat/any%3B%2B%3Btrip?");
            let (status, body) = if req.url().starts_with("/api/v1/icloud/account?") {
                (
                    200,
                    json!({"status": 200, "data": *signed_in.lock().unwrap()}),
                )
            } else if there {
                (200, json!({"status": 200, "data": data}))
            } else {
                (404, json!({"status": 404, "error": {"message": "no chat"}}))
            };
            let reply = tiny_http::Response::from_string(body.to_string())
                .with_status_code(tiny_http::StatusCode(status));
            let _ = req.respond(reply);
        }
    });
    let sense = stream_handler(addr).unwrap();
    let ask = |chat: &str| {
        sense.execute_action(&ActionRequest {
            meta: ouro_sense_sdk::HostMeta {
                nonce: "n".into(),
                seq: 1,
            },
            request_id: "who".into(),
            action: ActionName::PlacePeople,
            deadline: u64::MAX,
            args: json!({"conversation_id": chat}),
        })
    };
    let trip = "any;+;trip";
    let (pat, sam) = (
        json!({"address": "+1 (555) 010-0289"}),
        json!({"address": "Sam@example.test"}),
    );
    assert!(ask(trip).error.is_some(), "nobody listed");
    let agent = json!({"address": "+1 (555) 010-0000"});
    *members.lock().unwrap() = json!([pat, agent, sam]);
    let both = json!({"people": [{"account": "+15550100289"}, {"account": "sam@example.test"}]});
    assert_eq!(ask(trip).result, Some(both));
    // Sam left, which the next answer knows.
    *members.lock().unwrap() = json!([pat]);
    let one = json!({"people": [{"account": "+15550100289"}]});
    assert_eq!(ask(trip).result, Some(one));
    for unnamed in [" ", "BANK24", "urn:biz:0a1b2c3d", "urn:biz:a1@b2"] {
        *members.lock().unwrap() = json!([pat, {"address": unnamed}]);
        assert!(ask(trip).error.is_some(), "{unnamed} can't be named");
    }
    *members.lock().unwrap() = json!([pat]);
    *account.lock().unwrap() = json!({"apple_id": null, "active_alias": null});
    assert!(
        ask(trip).error.is_some(),
        "a signed-out Mac hears of no changes"
    );
    assert!(ask("any;+;other").error.is_some());
}
