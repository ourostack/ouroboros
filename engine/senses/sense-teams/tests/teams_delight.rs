//! The Teams sense as people meet it: a loopback `GET /health` that says why Teams is quiet
//! without leaking a secret, approval cards drawn as Adaptive Cards 1.5 whose presses come back
//! as the button's own answer, and chats that stay one conversation while channel posts thread
//! by their root message.
use crate::common::*;
use ouro_sense_sdk::telemetry::NullSink;
use ouro_sense_sdk::testing::{MockConnector, MockHost};
use ouro_sense_sdk::{
    ClientError, ComposedUi, ContentBlock, Decision, HostMeta, InboundAck, InboundParams, Limits,
    OutboundKind, OutboundParams, SenseHandler, UiAction, UiFact, UiStyle,
};
use sense_teams::card::{ADAPTIVE_CARD_VERSION, adaptive_card, summary};
use sense_teams::jwt::{AuthError, Jwk};
use sense_teams::{
    BotApi, HealthReport, Hub, InboundSink, JwtValidator, KeySource, OutboundConfig, SendHealth,
    ShutdownSignal, Stager, StagerConfig, StaticKeySet, StaticToken, TeamsConfig, TeamsHandler,
    TeamsSense, Webhook, WebhookConfig,
};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const T: Duration = Duration::from_secs(60);
const CONV: &str = "19:conv-1@thread.v2";
/// Synthetic stand-in for the Bot Framework app secret, registered for redaction.
const APP_SECRET: &str = "synthetic-app-secret-4242";

// ---------------------------------------------------------------------------------------------
// GET /health
// ---------------------------------------------------------------------------------------------

struct Stack {
    host: MockHost,
    connector: MockConnector,
    sense: TeamsSense,
    fake: Fake,
    addr: SocketAddr,
    _state: tempfile::TempDir,
}

fn stack_with(keys: Arc<dyn KeySource>) -> Stack {
    let (host, connector) = MockHost::new("sense-secret", Limits::default(), true);
    let handle = connector.share();
    let fake = Fake::start();
    let state = tempfile::tempdir().unwrap();
    let mut cfg = TeamsConfig::new(APP_ID, "127.0.0.1:0", state.path().to_path_buf());
    cfg.allow_loopback_http = true;
    cfg.conversations_file = Some(state.path().join("conversations.json"));
    cfg.redact_secrets.push(APP_SECRET.into());
    let sense = TeamsSense::start(
        cfg,
        "sense-secret",
        Arc::new(connector),
        keys,
        Arc::new(StaticToken("bot-token".into())),
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(T));
    let addr = sense.local_addr().unwrap();
    Stack {
        host,
        connector: handle,
        sense,
        fake,
        addr,
        _state: state,
    }
}

fn stack() -> Stack {
    stack_with(Arc::new(StaticKeySet::new(vec![key().jwk.clone()])))
}

/// What the listener answered: status, the headers that matter here, and the JSON body (`Null`
/// when there is none).
struct Answer {
    status: u16,
    content_type: String,
    cache_control: Option<String>,
    body: Value,
}

fn call(
    method: &str,
    addr: SocketAddr,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> Answer {
    let mut req = ureq::request(method, &format!("http://{addr}{path}")).timeout(T);
    for (name, value) in headers {
        req = req.set(name, value);
    }
    let result = match body {
        Some(b) => req
            .set("Content-Type", "application/json")
            .send_string(&b.to_string()),
        None => req.call(),
    };
    let resp = match result {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("transport error: {e}"),
    };
    let status = resp.status();
    let content_type = resp.content_type().to_string();
    let cache_control = resp.header("Cache-Control").map(str::to_string);
    let text = resp.into_string().unwrap();
    let body = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap()
    };
    Answer {
        status,
        content_type,
        cache_control,
        body,
    }
}

fn health(addr: SocketAddr) -> Answer {
    call("GET", addr, "/health", &[], None)
}

fn next_inbound(host: &MockHost) -> InboundParams {
    let frame = host.recv_method("sense.inbound", T).expect("inbound frame");
    let ouro_sense_sdk::Frame::Request { params, .. } = frame else {
        panic!("inbound is a request")
    };
    serde_json::from_value(params).expect("clean InboundParams")
}

#[test]
fn health_reports_the_link_routes_last_inbound_and_redacted_rejections() {
    let s = stack();
    let first = health(s.addr);
    assert_eq!(first.status, 200);
    assert_eq!(first.content_type, "application/json");
    assert_eq!(first.cache_control.as_deref(), Some("no-store"));
    // Every field is there from the start, so nobody guesses what a missing key means.
    let mut fields: Vec<&str> = first
        .body
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            "app_id",
            "connected",
            "consecutive_send_failures",
            "last_inbound_ms",
            "last_success_ms",
            "last_webhook_rejection",
            "model_login_rejected",
            "ok",
            "persisted_routes",
            "probes",
            "rejected_webhooks",
            "teams_ok",
        ]
    );
    assert_eq!(first.body["app_id"], APP_ID);
    assert_eq!(first.body["probes"], json!([]));
    assert_eq!(first.body["ok"], true);
    assert_eq!(first.body["connected"], true);
    assert_eq!(first.body["persisted_routes"], 0);
    assert_eq!(first.body["consecutive_send_failures"], 0);
    assert_eq!(first.body["rejected_webhooks"], 0);
    assert!(first.body["last_inbound_ms"].is_null());
    assert!(first.body["last_webhook_rejection"].is_null());

    // Teams gets through: the route persists and the report says when it last arrived.
    let auth = bearer(&s.fake.url);
    let hello = message(&s.fake.url, "d1", "hello");
    let delivered = call(
        "POST",
        s.addr,
        "/api/messages",
        &[("Authorization", auth.as_str())],
        Some(&hello),
    );
    assert_eq!(delivered.status, 200);
    next_inbound(&s.host);
    let after = health(s.addr).body;
    assert!(after["last_inbound_ms"].as_u64().is_some_and(|t| t > 0));
    assert_eq!(after["persisted_routes"], 1);
    assert_eq!(after["rejected_webhooks"], 0);

    // A delivery without a valid token is turned away, and only the loopback report says why.
    let spoof = message(&s.fake.url, "d2", "spoof");
    let unsigned = call("POST", s.addr, "/api/messages", &[], Some(&spoof));
    assert_eq!(unsigned.status, 401);
    assert!(unsigned.body.is_null(), "the reason is not sent back out");
    let report = health(s.addr).body;
    assert_eq!(report["rejected_webhooks"], 1);
    let last = &report["last_webhook_rejection"];
    assert_eq!(last["status"], 401);
    assert_eq!(last["path"], "/api/messages");
    assert_eq!(
        last["reason"],
        "unauthorized: Authorization header is missing or malformed"
    );
    assert!(last["at_ms"].as_u64().is_some_and(|t| t > 0));

    // A delivery to the wrong path (a typo in the bot's messaging endpoint) is counted under
    // the path it used, with the query dropped and every secret in it scrubbed.
    let jwt = "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJzeW50aGV0aWMifQ.c3ludGhldGljLXNpZ25hdHVyZQ";
    let lost = message(&s.fake.url, "d3", "lost");
    let wrong = call(
        "POST",
        s.addr,
        &format!("/api/{APP_SECRET}/{jwt}?access_token=leak-me"),
        &[("Authorization", auth.as_str())],
        Some(&lost),
    );
    assert_eq!(wrong.status, 404);
    let report = health(s.addr).body;
    assert_eq!(report["rejected_webhooks"], 2);
    let last = &report["last_webhook_rejection"];
    assert_eq!(last["status"], 404);
    assert_eq!(last["path"], "/api/[REDACTED]/[REDACTED]");
    assert_eq!(last["reason"], "unknown path");
    let raw = report.to_string();
    for secret in [
        APP_SECRET,
        jwt,
        "leak-me",
        "access_token",
        "sense-secret",
        &auth[7..],
    ] {
        assert!(!raw.contains(secret), "{secret} leaked: {raw}");
    }

    // Requests Teams never makes are someone else knocking, not webhooks that failed.
    assert_eq!(call("GET", s.addr, "/wp-login.php", &[], None).status, 404);
    assert_eq!(call("GET", s.addr, "/api/messages", &[], None).status, 405);
    assert_eq!(health(s.addr).body["rejected_webhooks"], 2);
    s.sense.stop();
}

#[test]
fn a_probe_through_the_webhook_shows_only_in_the_loopback_report() {
    let s = stack();
    let nonce = "0123456789abcdef0123456789abcdef";
    let probe = |nonce: &str| {
        call(
            "GET",
            s.addr,
            "/api/messages",
            &[("X-Ouro-Probe", nonce)],
            None,
        )
    };
    let answer = probe(nonce);
    assert_eq!(answer.status, 405);
    assert!(answer.body.is_null(), "the nonce is not sent back out");
    let long = "a".repeat(65);
    for not_a_nonce in ["short", "not hex at all, not hex at all!", long.as_str()] {
        assert_eq!(probe(not_a_nonce).status, 405);
    }
    let posted = call(
        "POST",
        s.addr,
        "/api/messages",
        &[("X-Ouro-Probe", "fedcba9876543210fedcba9876543210")],
        Some(&json!({})),
    );
    assert_eq!(posted.status, 401);
    let report = health(s.addr).body;
    assert_eq!(report["probes"], json!([nonce]));
    assert_eq!(report["app_id"], APP_ID);
    // A probe is not a webhook Teams sent; the empty POST above is.
    assert_eq!(report["rejected_webhooks"], 1);
    for n in 0..40 {
        probe(format!("{n:032x}").as_str());
    }
    let kept = health(s.addr).body["probes"].as_array().unwrap().clone();
    assert_eq!(kept.len(), 32);
    assert_eq!(kept[31], format!("{:032x}", 39));
    s.sense.stop();
}

#[test]
fn health_answers_only_callers_on_this_machine() {
    let s = stack();
    let port = s.addr.port();
    for (header, value) in [
        ("Host", "bot.example.test"),
        ("Host", "localhost.example.test"),
        ("X-Forwarded-For", "203.0.113.9"),
        ("Forwarded", "for=203.0.113.9"),
        ("X-Forwarded-Proto", "https"),
        ("Origin", "https://evil.example.test"),
        ("Origin", "null"),
    ] {
        let answer = call("GET", s.addr, "/health", &[(header, value)], None);
        assert_eq!(answer.status, 403, "{header}: {value}");
        assert_eq!(
            answer.body,
            json!({"ok": false, "problem": "GET /health answers loopback callers only"}),
            "{header}: {value}"
        );
        assert_eq!(answer.cache_control.as_deref(), Some("no-store"));
    }
    let (host, origin) = (
        format!("localhost:{port}"),
        format!("http://127.0.0.1:{port}"),
    );
    let local = call(
        "GET",
        s.addr,
        "/health?pretty=1",
        &[("Host", host.as_str()), ("Origin", origin.as_str())],
        None,
    );
    assert_eq!(local.status, 200);
    assert_eq!(local.body["connected"], true);
    assert_eq!(
        call("POST", s.addr, "/health", &[], Some(&json!({}))).status,
        405
    );
    // Turning a health caller away is not a webhook failure.
    assert_eq!(health(s.addr).body["rejected_webhooks"], 0);
    s.sense.stop();
}

#[test]
fn health_fails_while_the_host_link_is_down() {
    let s = stack();
    assert_eq!(health(s.addr).status, 200);
    MockHost::refuse_next(&s.connector, 99);
    s.host.drop_connection();
    let mut report = health(s.addr);
    for _ in 0..200 {
        if report.body["connected"] == false {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
        report = health(s.addr);
    }
    assert_eq!(report.status, 503);
    assert_eq!(report.body["ok"], false);
    assert_eq!(report.body["connected"], false);
    assert_eq!(
        report.body["consecutive_send_failures"], 0,
        "sending never failed; the link did"
    );
    s.sense.stop();
}

/// A key source that cannot reach Microsoft's signing keys, and says so with a secret in tow.
struct NoKeys;

impl KeySource for NoKeys {
    fn key(&self, _kid: &str) -> Result<Option<Jwk>, AuthError> {
        Err(AuthError::KeysUnavailable(format!(
            "fetch failed with Bearer {APP_SECRET}"
        )))
    }
}

#[test]
fn health_counts_deliveries_whose_token_could_not_be_checked() {
    let s = stack_with(Arc::new(NoKeys));
    let auth = bearer(&s.fake.url);
    let hi = message(&s.fake.url, "k1", "hi");
    let answer = call(
        "POST",
        s.addr,
        "/api/messages",
        &[("Authorization", auth.as_str())],
        Some(&hi),
    );
    assert_eq!(answer.status, 503, "Teams is asked to try again");
    let report = health(s.addr).body;
    assert_eq!(report["rejected_webhooks"], 1);
    let last = &report["last_webhook_rejection"];
    assert_eq!(last["status"], 503);
    let reason = last["reason"].as_str().unwrap();
    assert!(
        reason.starts_with("signing keys unavailable: fetch failed"),
        "{reason}"
    );
    assert!(!reason.contains(APP_SECRET), "{reason}");
    s.sense.stop();
}

#[test]
fn a_recorded_rejection_keeps_no_query_and_no_secret() {
    let h = SendHealth::new();
    h.register_secret(APP_SECRET);
    let kept = h.record_webhook_rejection(
        7,
        401,
        &format!("/api/messages?token={APP_SECRET}#frag"),
        &format!("unauthorized: Bearer abc.def {APP_SECRET}\n client_secret=xyz"),
    );
    assert_eq!(kept.status, 401);
    assert_eq!(kept.path, "/api/messages");
    assert_eq!(kept.at_ms, 7);
    for leak in [APP_SECRET, "abc.def", "xyz", "\n"] {
        assert!(!kept.reason.contains(leak), "{leak:?} in {}", kept.reason);
    }
    let blank = h.record_webhook_rejection(8, 400, "", "   ");
    assert_eq!(blank.path, "/");
    assert_eq!(blank.reason, "webhook rejected");
    let snapshot = h.snapshot();
    assert_eq!(snapshot.rejected_webhooks, 2);
    assert_eq!(snapshot.last_webhook_rejection, Some(blank));

    // `ok` needs both a healthy sender and a live host link.
    assert!(HealthReport::new(snapshot.clone(), true, false, 3).ok);
    let down = HealthReport::new(snapshot.clone(), false, false, 3);
    assert!(!down.ok && !down.connected);
    assert_eq!(down.persisted_routes, 3);
    // Teams itself works while the model refuses the sign-in, and nobody is answered.
    let refused = HealthReport::new(snapshot, true, true, 3);
    assert!(!refused.ok && refused.connected && refused.teams_ok);
}

#[test]
fn health_is_503_while_the_host_says_the_model_refuses_the_sign_in() {
    let s = stack();
    for refused in [true, false] {
        let answer = json!({"model_login_rejected": refused});
        assert!(s.host.push("sense.health", &answer, None));
        let deadline = std::time::Instant::now() + T;
        let mut report = health(s.addr);
        while report.body["model_login_rejected"] != refused {
            assert!(std::time::Instant::now() < deadline, "{}", report.body);
            std::thread::sleep(Duration::from_millis(10));
            report = health(s.addr);
        }
        assert_eq!(report.status, if refused { 503 } else { 200 });
        assert_eq!(report.body["ok"], !refused);
        assert_eq!(report.body["connected"], true);
        assert_eq!(report.body["teams_ok"], true);
    }
    s.sense.stop();
}

// ---------------------------------------------------------------------------------------------
// Approval cards and the answers that come back
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Sink {
    events: Mutex<Vec<InboundParams>>,
}

impl InboundSink for Sink {
    fn send_inbound(&self, params: &InboundParams) -> Result<InboundAck, ClientError> {
        self.events.lock().unwrap().push(params.clone());
        Ok(InboundAck {
            accepted: true,
            duplicate: false,
            seq: Some(1),
        })
    }
}

/// One chat as the sense sees it: the webhook Teams posts to and the handler the host sends
/// through, sharing one hub, with a fake Bot Framework service on the other end.
struct Chat {
    fake: Fake,
    handler: TeamsHandler,
    webhook: Webhook,
    hub: Arc<Hub>,
    sink: Arc<Sink>,
    _staging: tempfile::TempDir,
}

fn chat() -> Chat {
    let fake = Fake::start();
    let hub = Arc::new(Hub::new());
    let sink = Arc::new(Sink::default());
    let staging = tempfile::tempdir().unwrap();
    let mut stager = StagerConfig::new(staging.path().to_path_buf());
    stager.allow_loopback_http = true;
    let webhook = Webhook::new(
        JwtValidator::new(Arc::new(StaticKeySet::new(vec![key().jwk.clone()])), APP_ID),
        WebhookConfig {
            allowed_tenants: vec![],
            allow_loopback_http: true,
        },
        Arc::clone(&hub),
        Arc::new(Stager::new(
            stager,
            Arc::new(StaticToken("bot-token".into())),
        )),
        Arc::clone(&sink) as Arc<dyn InboundSink>,
        Arc::new(NullSink),
    );
    let handler = TeamsHandler::new(
        Arc::clone(&hub),
        Arc::new(BotApi::new(Arc::new(StaticToken("bot-token".into())), true)),
        OutboundConfig::default(),
        Arc::new(NullSink),
        Arc::new(ShutdownSignal::default()),
    );
    Chat {
        fake,
        handler,
        webhook,
        hub,
        sink,
        _staging: staging,
    }
}

impl Chat {
    fn heard(&self) -> usize {
        self.sink.events.lock().unwrap().len()
    }

    /// Posts `act` as Teams would, signed for its service URL; returns what reached the host,
    /// if anything did.
    fn deliver(&self, act: &Value) -> Option<InboundParams> {
        let before = self.heard();
        let reply = self
            .webhook
            .handle(Some(&bearer(&self.fake.url)), act.to_string().as_bytes());
        assert_eq!(reply.status, 200, "{act}");
        let events = self.sink.events.lock().unwrap();
        (events.len() > before).then(|| events[events.len() - 1].clone())
    }

    fn hear(&self, act: &Value) -> InboundParams {
        self.deliver(act).expect("the activity reaches the host")
    }

    /// The agent says something; returns the activity Teams received.
    fn say(&self, key: &str, text: &str, ui: Option<ComposedUi>, thread: Option<&str>) -> Value {
        let mut p = params(OutboundKind::Message, key, None, text);
        p.composed_ui = ui;
        p.thread_id = thread.map(Into::into);
        self.handler.outbound(p).unwrap();
        self.fake.posts().last().unwrap().body.clone()
    }
}

fn params(kind: OutboundKind, key: &str, stream: Option<&str>, text: &str) -> OutboundParams {
    OutboundParams {
        asked_by: None,
        in_reply_to: None,
        meta: HostMeta {
            nonce: String::new(),
            seq: 0,
        },
        idempotency_key: key.into(),
        transport: "teams".into(),
        conversation_id: CONV.into(),
        thread_id: None,
        kind,
        stream_id: stream.map(Into::into),
        text: text.into(),
        composed_ui: None,
        attachments: vec![],
    }
}

fn approval() -> ComposedUi {
    ComposedUi {
        title: "Ship the release?".into(),
        body: "Version 2.0 to\n  production.".into(),
        facts: vec![UiFact {
            label: "Changes".into(),
            value: "12".into(),
        }],
        actions: vec![
            UiAction {
                id: "approve".into(),
                label: "Approve".into(),
                style: UiStyle::Primary,
                approval_digest: Some("digest-1".into()),
            },
            UiAction {
                id: "deny".into(),
                label: "Deny".into(),
                style: UiStyle::Destructive,
                approval_digest: Some("digest-1".into()),
            },
        ],
    }
}

fn answer(request_id: &str, digest: &str, decision: Decision) -> Vec<ContentBlock> {
    vec![ContentBlock::ApprovalAnswer {
        request_id: request_id.into(),
        digest: digest.into(),
        decision,
    }]
}

fn text(t: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text { text: t.into() }]
}

/// A card button press as Teams posts an `Action.Submit`: a message whose `value` is the
/// button's data.
fn press(c: &Chat, id: &str, data: Value) -> Value {
    let mut act = message(&c.fake.url, id, "");
    act["value"] = data;
    act
}

#[test]
fn an_approval_is_a_clean_adaptive_card_1_5_sent_on_its_own() {
    let c = chat();
    c.hear(&message(&c.fake.url, "m1", "ready to ship?"));
    let sent = c.say("o1", "ignored beside a card", Some(approval()), None);
    assert_eq!(c.fake.posts().len(), 1, "one message: the card");
    assert_eq!(sent["text"], "", "no copy of the card beside it");
    assert_eq!(
        sent["summary"], "Ship the release?: Version 2.0 to production.",
        "one plain line sums it up"
    );
    let attachments = sent["attachments"].as_array().unwrap();
    assert_eq!(attachments.len(), 1);
    assert_eq!(
        attachments[0]["contentType"],
        "application/vnd.microsoft.card.adaptive"
    );
    let card = &attachments[0]["content"];
    assert_eq!(ADAPTIVE_CARD_VERSION, "1.5");
    assert_eq!(
        card,
        &json!({
            "type": "AdaptiveCard",
            "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
            "version": "1.5",
            "fallbackText": "**Ship the release?**\nVersion 2.0 to\n  production.\n- Changes: 12\nReply with a number:\n1. Approve\n2. Deny",
            "body": [
                {"type": "TextBlock", "text": "Ship the release?", "style": "heading", "weight": "Bolder", "size": "Medium", "wrap": true},
                {"type": "TextBlock", "text": "Version 2.0 to\n  production.", "wrap": true},
                {"type": "FactSet", "facts": [{"title": "Changes", "value": "12"}]},
            ],
            "actions": [
                {"type": "Action.Submit", "title": "Approve", "style": "positive",
                 "data": {"action_id": "approve", "approval_digest": "digest-1", "decision": "granted"}},
                {"type": "Action.Submit", "title": "Deny", "style": "destructive",
                 "data": {"action_id": "deny", "approval_digest": "digest-1", "decision": "denied"}},
            ],
        })
    );
    assert_eq!(card, &adaptive_card(&approval()));
    assert!(sent.get("replyToId").is_none());
}

#[test]
fn a_command_on_a_card_is_shown_as_written() {
    let mut ui = approval();
    ui.body = "Run `shell`\n\n```\n{\"command\":\"rm *_old*\"}\n```".into();
    assert_eq!(
        adaptive_card(&ui)["body"].as_array().unwrap()[1..3],
        [
            json!({"type": "TextBlock", "text": "Run `shell`", "wrap": true}),
            json!({"type": "RichTextBlock", "inlines": [{"type": "TextRun",
                "text": "{\"command\":\"rm *_old*\"}", "fontType": "Monospace"}]}),
        ]
    );
    assert_eq!(
        summary(&ui),
        "Ship the release?: Run `shell` {\"command\":\"rm *_old*\"}"
    );
}

#[test]
fn a_long_summary_is_cut_to_one_short_line() {
    let mut ui = approval();
    ui.body = "word ".repeat(100);
    let line = summary(&ui);
    assert_eq!(line.chars().count(), 200);
    assert!(line.starts_with("Ship the release?: word word"));
    assert!(line.ends_with('\u{2026}'));
    ui.title = "  ".into();
    ui.body = "Only a body".into();
    assert_eq!(summary(&ui), "Only a body");
}

#[test]
fn an_approval_after_a_streamed_answer_is_a_card_under_it() {
    let c = chat();
    c.hear(&message(&c.fake.url, "m1", "ready to ship?"));
    let sid = Some("st-1");
    c.handler
        .outbound(params(
            OutboundKind::StreamStart,
            "s0",
            sid,
            "Checking the release",
        ))
        .unwrap();
    let mut fin = params(OutboundKind::StreamFinal, "sf", sid, "");
    fin.composed_ui = Some(approval());
    c.handler.outbound(fin).unwrap();
    let posts = c.fake.posts();
    let last = posts.last().unwrap();
    assert_eq!(last.method, "POST");
    let chat = c.fake.chat();
    assert_eq!(chat.len(), 2, "the words stay, the card comes under them");
    assert!(chat[0].text == "Checking the release" && !chat[0].open);
    assert_eq!(last.body["text"], "");
    assert_eq!(last.body["summary"], summary(&approval()));
    assert_eq!(
        last.body["attachments"][0]["content"],
        adaptive_card(&approval())
    );
    // Typing a number from the fallback answers it too.
    let typed = c.hear(&message(&c.fake.url, "m2", "1"));
    assert_eq!(
        typed.content_blocks,
        answer("approve", "digest-1", Decision::Granted)
    );
}

#[test]
fn a_card_press_comes_back_as_the_buttons_answer_and_spends_the_card() {
    let c = chat();
    c.hear(&message(&c.fake.url, "m1", "ready to ship?"));
    let sent = c.say("o1", "", Some(approval()), None);
    let deny = sent["attachments"][0]["content"]["actions"][1]["data"].clone();
    let heard = c.hear(&press(&c, "m2", deny.clone()));
    assert_eq!(
        heard.content_blocks,
        answer("deny", "digest-1", Decision::Denied)
    );
    assert_eq!(heard.thread_id, None);
    // The card is answered: neither a typed number nor the other button answers it again.
    assert_eq!(
        c.hear(&message(&c.fake.url, "m3", "1")).content_blocks,
        text("1")
    );
    assert!(c.hub.take_option(CONV, 2).is_none());
}

#[test]
fn a_press_that_claims_another_decision_gets_the_buttons_own() {
    let c = chat();
    c.hear(&message(&c.fake.url, "m1", "ready to ship?"));
    c.say("o1", "", Some(approval()), None);
    // The Deny button's data, with its decision flipped on the way in.
    let tampered =
        json!({"action_id": "deny", "approval_digest": "digest-1", "decision": "granted"});
    assert_eq!(
        c.hear(&press(&c, "m2", tampered)).content_blocks,
        answer("deny", "digest-1", Decision::Denied)
    );
}

#[test]
fn an_invoke_press_from_a_one_on_one_chat_marked_group_answers_the_card() {
    let c = chat();
    c.hear(&message(&c.fake.url, "m1", "ready to ship?"));
    let sent = c.say("o1", "", Some(approval()), None);
    let approve = sent["attachments"][0]["content"]["actions"][0]["data"].clone();
    let mut invoke = message(&c.fake.url, "inv-1", "");
    invoke["type"] = json!("invoke");
    invoke["name"] = json!("adaptiveCard/action");
    invoke["conversation"]["conversationType"] = json!("groupChat");
    invoke["value"] = json!({"action": {"type": "Action.Execute", "data": approve}});
    let reply = c
        .webhook
        .handle(Some(&bearer(&c.fake.url)), invoke.to_string().as_bytes());
    assert_eq!(reply.status, 200);
    let body: Value = serde_json::from_str(reply.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["statusCode"], 200);
    let heard = c.sink.events.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        heard.content_blocks,
        answer("approve", "digest-1", Decision::Granted)
    );
    assert_eq!(heard.thread_id, None, "still the same conversation");
}

#[test]
fn a_press_from_an_older_card_goes_to_the_host_and_leaves_the_current_card_open() {
    let c = chat();
    c.hear(&message(&c.fake.url, "m1", "ready to ship?"));
    c.say("o1", "", Some(approval()), None);
    // A card sent before a restart, or an older one: the host checks its digest itself.
    let stale =
        json!({"action_id": "approve", "approval_digest": "digest-0", "decision": "granted"});
    assert_eq!(
        c.hear(&press(&c, "m2", stale)).content_blocks,
        answer("approve", "digest-0", Decision::Granted)
    );
    // The current card still answers.
    assert_eq!(
        c.hear(&message(&c.fake.url, "m3", "2")).content_blocks,
        answer("deny", "digest-1", Decision::Denied)
    );
    // A press with no digest names no approval and never reaches the host.
    let blank = json!({"action_id": "approve", "approval_digest": "  ", "decision": "granted"});
    assert!(c.deliver(&press(&c, "m4", blank)).is_none());
}

// ---------------------------------------------------------------------------------------------
// One-on-one continuity and channel threads
// ---------------------------------------------------------------------------------------------

#[test]
fn a_quoted_reply_in_a_one_on_one_chat_stays_in_the_conversation() {
    let c = chat();
    let first = c.hear(&message(
        &c.fake.url,
        "1700000000001",
        "can you check the release?",
    ));
    assert_eq!(first.thread_id, None);
    let receipt = c
        .handler
        .outbound(params(OutboundKind::Message, "o1", None, "It is ready."))
        .unwrap();
    assert!(c.fake.posts()[0].body.get("replyToId").is_none());
    // The id the service gave the agent's message.
    let agent_msg = receipt.external_message_id.as_str();

    // The person quotes the agent's message, as Teams sends a quoted reply.
    let mut quote = message(
        &c.fake.url,
        "1700000000002",
        &format!("<quoted messageId=\"{agent_msg}\"/>Ship it then"),
    );
    quote["replyToId"] = json!(agent_msg);
    quote["entities"] = json!([{
        "type": "quotedReply",
        "quotedReply": {
            "messageId": agent_msg,
            "senderId": "28:bot-1",
            "senderName": "Bot",
            "preview": "It is ready.",
            "time": "2030-01-02T03:04:00.000Z",
            "isReplyDeleted": false,
            "validatedMessageReference": true,
        },
    }]);
    let heard = c.hear(&quote);
    assert_eq!(heard.thread_id, None, "the chat stays one session");
    assert_eq!(heard.content_blocks, text("Ship it then"));
    assert_eq!(
        heard.transport_meta["reply_to"],
        json!({
            "message_id": agent_msg,
            "text": "It is ready.",
            "sender_name": "Bot",
            "from_me": true,
        })
    );
    // The agent's next message stays top-level in the chat too.
    assert!(
        c.say("o2", "Shipping.", None, None)
            .get("replyToId")
            .is_none()
    );

    // Quoting someone else names them as inbound senders are named; a deleted quote keeps
    // only who and which.
    let mut other = message(&c.fake.url, "1700000000003", "agreed");
    other["entities"] = json!([{
        "type": "quotedReply",
        "quotedReply": {
            "messageId": "1699999999999",
            "senderId": "8:orgid:aad-user-2",
            "senderName": "Pat Example",
            "preview": "gone",
            "isReplyDeleted": true,
        },
    }]);
    assert_eq!(
        c.hear(&other).transport_meta["reply_to"],
        json!({
            "message_id": "1699999999999",
            "sender_name": "Pat Example",
            "from_me": false,
            "sender_external_id": "aad-user-2",
        })
    );

    // Quoting oneself names the sender exactly as their own messages do.
    let mut own = message(&c.fake.url, "1700000000004", "as I said");
    own["entities"] = json!([{
        "type": "quotedReply",
        "quotedReply": {"messageId": "1700000000002", "senderId": "29:user-1", "preview": "Ship it then"},
    }]);
    let heard = c.hear(&own);
    assert_eq!(heard.transport_meta["reply_to"]["from_me"], false);
    assert_eq!(
        heard.transport_meta["reply_to"]["sender_external_id"],
        heard.sender_external_id
    );
}

#[test]
fn replies_in_a_chat_carry_what_they_answer_without_starting_a_thread() {
    let c = chat();
    let mut in_thread = message(&c.fake.url, "1700000000010", "and the docs?");
    in_thread["conversation"]["conversationType"] = json!("groupChat");
    in_thread["replyToId"] = json!("1700000000001");
    let heard = c.hear(&in_thread);
    assert_eq!(heard.thread_id, None);
    assert_eq!(
        heard.transport_meta["reply_to"],
        json!({"message_id": "1700000000001"})
    );

    // An encrypted `replyToId` names no message, so nothing is claimed.
    let mut opaque = message(&c.fake.url, "1700000000011", "more");
    opaque["replyToId"] = json!("f:QmFzZTY0T3BhcXVlSWQ=");
    let heard = c.hear(&opaque);
    assert_eq!(heard.thread_id, None);
    assert!(heard.transport_meta.get("reply_to").is_none());

    // A reply chain other than the message itself names the message it answers.
    let mut chained = message(&c.fake.url, "1700000000012", "following up");
    chained["channelData"]["replyChain"] = json!({"id": "1700000000010"});
    assert_eq!(
        c.hear(&chained).transport_meta["reply_to"],
        json!({"message_id": "1700000000010"})
    );
    let mut root = message(&c.fake.url, "1700000000013", "new topic");
    root["channelData"]["replyChain"] = json!({"id": "1700000000013"});
    assert!(c.hear(&root).transport_meta.get("reply_to").is_none());
}

/// A channel post in the thread rooted at `root`, as Teams sends it.
fn channel_post(c: &Chat, id: &str, text: &str, root: &str) -> Value {
    let mut act = message(&c.fake.url, id, text);
    act["conversation"]["conversationType"] = json!("channel");
    act["channelData"]["channel"] = json!({"id": "19:general@thread.tacv2"});
    act["channelData"]["replyChain"] = json!({"id": root});
    act
}

#[test]
fn channel_posts_thread_by_their_root_message() {
    let c = chat();
    let root = c.hear(&channel_post(
        &c,
        "1700000000100",
        "release notes are up",
        "1700000000100",
    ));
    let reply = c.hear(&channel_post(
        &c,
        "1700000000101",
        "<quoted messageId=\"1700000000100\"/>thanks",
        "1700000000100",
    ));
    let other = c.hear(&channel_post(
        &c,
        "1700000000200",
        "a different topic",
        "1700000000200",
    ));
    assert_eq!(root.thread_id.as_deref(), Some("1700000000100"));
    assert_eq!(reply.thread_id.as_deref(), Some("1700000000100"));
    assert_eq!(reply.content_blocks, text("thanks"));
    assert_eq!(other.thread_id.as_deref(), Some("1700000000200"));

    // The agent answers in the thread it was asked in.
    let said = c.say("o1", "On it.", None, Some("1700000000100"));
    assert_eq!(said["replyToId"], "1700000000100");

    // A client that sends no reply chain still threads by `replyToId`.
    let mut legacy = message(&c.fake.url, "1700000000300", "older client");
    legacy["conversation"]["conversationType"] = json!("channel");
    legacy["replyToId"] = json!("1700000000200");
    assert_eq!(c.hear(&legacy).thread_id.as_deref(), Some("1700000000200"));
}
