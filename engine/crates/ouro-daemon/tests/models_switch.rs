//! `ouro-v2 models`: what an agent's own credential lists, which models are later releases of its
//! lanes', and a switch that writes agent.json only after the new model answers on each lane.

use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::MemorySink;
use ouro_core::{Clock, ManualClock};
use ouro_daemon::credentials::{CredentialManager, MemoryKeychain};
use ouro_daemon::models::{self, Switch, SwitchError};
use ouro_daemon::providers::{self, Silence};
use ouro_mind::{Bundle, LaneName};
use ouro_providers::{
    BuildContext, FakeResponse, FakeTransport, HttpRequest, HttpResponse, HttpTransport,
    RecordingSleeper, TransportError,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const AGENT_JSON: &str = r#"{
  "name": "mover",
  "outward": {"provider": "anthropic", "model": "claude-opus-5.6", "effort": "high"},
  "inner": {
    "provider": "anthropic",
    "model": "claude-opus-5.6"
  },
  "senses": {"cli": {"enabled": true}}
}
"#;

fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("mover.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join("agent.json"), AGENT_JSON).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "I keep promises.").unwrap();
    root
}

fn creds() -> Arc<CredentialManager> {
    let creds = CredentialManager::new("mover", Arc::new(SecretRedactor::new()))
        .with_keychain(Arc::new(MemoryKeychain::new()));
    creds
        .store("anthropic", "sk-ant-mover-key-0123456789")
        .unwrap();
    Arc::new(creds)
}

fn listing(ids: &[&str]) -> FakeResponse {
    let data: Vec<Value> = ids.iter().map(|id| json!({"id": id})).collect();
    FakeResponse::json(200, &json!({ "data": data }))
}

fn answer() -> FakeResponse {
    let events = [
        json!({"type":"message_start","message":{"usage":{"input_tokens":5}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"OK"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
        json!({"type":"message_stop"}),
    ];
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    FakeResponse::sse(&body)
}

fn switch(
    root: &Path,
    model: &str,
    lanes: Vec<LaneName>,
    transport: Arc<dyn HttpTransport>,
) -> Result<Vec<models::Moved>, SwitchError> {
    let clock = Arc::new(ManualClock::new(1_000));
    switch_at(root, model, lanes, transport, clock)
}

/// [`switch`], on a clock that waiting moves.
fn switch_at(
    root: &Path,
    model: &str,
    lanes: Vec<LaneName>,
    transport: Arc<dyn HttpTransport>,
    clock: Arc<ManualClock>,
) -> Result<Vec<models::Moved>, SwitchError> {
    let sleeper = Arc::new(RecordingSleeper::advancing(clock.clone()));
    let agent = Bundle::load(root).unwrap().agent;
    models::switch_lanes(
        root,
        &agent,
        &Switch {
            lanes,
            provider: "anthropic".into(),
            model: model.into(),
        },
        &creds(),
        transport,
        clock,
        sleeper,
        &SecretRedactor::new(),
        &MemorySink::default(),
    )
}

fn message_requests(transport: &FakeTransport) -> Vec<Value> {
    transport
        .requests()
        .into_iter()
        .filter(|r| r.url.contains("/v1/messages"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

#[test]
fn a_later_release_the_credential_lists_is_named_for_each_lane_on_its_line() {
    let dir = tempfile::tempdir().unwrap();
    let agent = Bundle::load(bundle(dir.path())).unwrap().agent;
    let transport = Arc::new(FakeTransport::new());
    transport.route(
        "/v1/models",
        listing(&["claude-opus-5.6", "claude-opus-5.7", "claude-sonnet-5.8"]),
    );
    let ctx = BuildContext {
        transport,
        clock: Arc::new(ManualClock::new(1_000)),
        sink: Arc::new(MemorySink::default()),
    };
    let offer =
        providers::provider_offer("anthropic", &creds(), &ctx, &SecretRedactor::new()).unwrap();
    assert_eq!(offer.models.len(), 3);
    let newer = models::newer_models(&agent, &[offer]);
    assert_eq!(newer.len(), 1, "{newer:?}");
    assert_eq!(newer[0].model, "claude-opus-5.7");
    assert_eq!(
        newer[0].lanes,
        [
            (LaneName::Outward, "claude-opus-5.6".to_string()),
            (LaneName::Inner, "claude-opus-5.6".to_string())
        ]
    );
    assert_eq!(
        models::lanes_to_move(&agent, "claude-opus-5.7", None),
        [LaneName::Outward, LaneName::Inner]
    );
    assert!(models::lanes_to_move(&agent, "claude-sonnet-5.8", None).is_empty());
}

#[test]
fn a_model_that_answers_moves_the_lanes_and_keeps_every_other_byte() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let transport = Arc::new(FakeTransport::new());
    transport.route(
        "/v1/models",
        listing(&["claude-opus-5.6", "claude-opus-5.7"]),
    );
    transport.route("/v1/messages", answer());
    let moved = switch(
        &root,
        "claude-opus-5.7",
        vec![LaneName::Outward, LaneName::Inner],
        transport.clone(),
    )
    .unwrap();
    assert_eq!(moved.len(), 2);
    assert_eq!(moved[0].from.as_deref(), Some("claude-opus-5.6"));
    let written = std::fs::read_to_string(root.join("agent.json")).unwrap();
    assert_eq!(
        written,
        AGENT_JSON.replace("claude-opus-5.6", "claude-opus-5.7")
    );
    // One test request per lane, on the new model, the outward one with its own effort.
    let asked = message_requests(&transport);
    assert_eq!(asked.len(), 2);
    assert!(asked.iter().all(|b| b["model"] == "claude-opus-5.7"));
    assert!(asked[0].to_string().contains("effort"), "{}", asked[0]);
}

#[test]
fn a_model_that_fails_its_test_leaves_agent_json_as_it_was_with_the_providers_error() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let transport = Arc::new(FakeTransport::new());
    transport.route(
        "/v1/models",
        listing(&["claude-opus-5.6", "claude-opus-5.7"]),
    );
    transport.route(
        "/v1/messages",
        FakeResponse::json(
            400,
            &json!({"type": "error", "error": {"type": "invalid_request_error", "message": "effort high is not supported by this model"}}),
        ),
    );
    let err = switch(
        &root,
        "claude-opus-5.7",
        vec![LaneName::Outward, LaneName::Inner],
        transport,
    )
    .unwrap_err();
    match &err {
        SwitchError::TestFailed {
            lane, error, cause, ..
        } => {
            assert_eq!((*lane, *cause), (LaneName::Outward, Silence::Refused));
            assert!(error.contains("effort high is not supported"), "{error}");
        }
        other => panic!("{other:?}"),
    }
    assert!(err.to_string().contains("`outward` lane's test request"));
    let after = std::fs::read_to_string(root.join("agent.json")).unwrap();
    assert_eq!(after, AGENT_JSON);
}

/// A provider whose every reply to a message takes `takes_ms`; its listing is instant.
struct Slow {
    replies: FakeTransport,
    clock: Arc<ManualClock>,
    takes_ms: u64,
}

impl HttpTransport for Slow {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        if req.url.contains("/v1/messages") {
            self.clock.advance(self.takes_ms);
        }
        self.replies.send(req)
    }
}

/// Moves both lanes on a provider that sends `replies` in turn, each after `takes_ms`: what came
/// of it, how long the whole move took, and how often the model was asked.
fn move_both(
    replies: Vec<Result<FakeResponse, TransportError>>,
    takes_ms: u64,
) -> (Result<Vec<models::Moved>, SwitchError>, u64, usize) {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let fake = FakeTransport::new();
    fake.route("/v1/models", listing(&["claude-opus-5.7"]));
    for reply in replies {
        match reply {
            Ok(reply) => fake.push(reply),
            Err(error) => fake.push_error(error),
        };
    }
    let clock = Arc::new(ManualClock::new(1_000));
    let slow = Arc::new(Slow {
        replies: fake,
        clock: clock.clone(),
        takes_ms,
    });
    let lanes = vec![LaneName::Outward, LaneName::Inner];
    let moved = switch_at(&root, "claude-opus-5.7", lanes, slow.clone(), clock.clone());
    let after = std::fs::read_to_string(root.join("agent.json")).unwrap();
    assert_eq!(after == AGENT_JSON, moved.is_err());
    let took = clock.now_ms() - 1_000;
    (moved, took, message_requests(&slow.replies).len())
}

/// What kept the model from answering, and the wait its provider asked for.
fn why(moved: Result<Vec<models::Moved>, SwitchError>) -> (Silence, Option<u64>) {
    match moved {
        Err(SwitchError::TestFailed {
            cause,
            retry_after_ms,
            ..
        }) => (cause, retry_after_ms),
        other => panic!("{other:?}"),
    }
}

fn limited(seconds: &str) -> Result<FakeResponse, TransportError> {
    Ok(FakeResponse::new(429, "busy").with_header("retry-after", seconds))
}

#[test]
fn a_provider_that_is_busy_for_a_moment_is_asked_again() {
    let (moved, took, asked) = move_both(vec![Ok(answer()), limited("5"), Ok(answer())], 2_000);
    let moved = moved.unwrap();
    assert_eq!((moved.len(), asked), (2, 3));
    assert_eq!(took, 11_000);
    // The wait isn't the model's.
    assert_eq!(moved[1].answered_ms, 2_000);
}

#[test]
fn a_limit_that_resets_every_minute_is_waited_out() {
    let named = vec![limited("60"), Ok(answer()), Ok(answer())];
    let (moved, took, _) = move_both(named, 300);
    assert_eq!(moved.unwrap().len(), 2);
    assert_eq!(took, 60_900);
    // Eleven refusals without a named wait take the asking past a minute.
    let mut unnamed: Vec<_> = (0..11)
        .map(|_| Ok(FakeResponse::new(429, "busy")))
        .collect();
    unnamed.extend([Ok(answer()), Ok(answer())]);
    let (moved, took, _) = move_both(unnamed, 0);
    assert_eq!(moved.unwrap().len(), 2);
    assert!(took > 60_000, "{took}");
}

#[test]
fn a_model_that_thinks_for_most_of_a_minute_still_moves_both_lanes() {
    let replies = vec![Ok(answer()), limited("5"), Ok(answer())];
    let (moved, ..) = move_both(replies, 50_000);
    assert_eq!(moved.unwrap().len(), 2);
}

#[test]
fn both_lanes_together_lose_75_seconds_at_most_to_a_busy_provider() {
    // The first lane is busy for 50 s, and the second never stops being busy.
    let mut replies: Vec<_> = (0..5).map(|_| limited("10")).collect();
    replies.push(Ok(answer()));
    replies.extend((0..60).map(|_| limited("1")));
    let (moved, took, _) = move_both(replies, 0);
    assert_eq!(why(moved), (Silence::Busy, Some(1_000)));
    assert!((60_000..=75_000).contains(&took), "{took}");
}

#[test]
fn a_provider_that_no_short_wait_helps_is_not_waited_for() {
    // It asked for half an hour, over its limit or in an outage.
    for status in [429, 503] {
        let reply = FakeResponse::new(status, "busy").with_header("retry-after", "1800");
        let (moved, took, asked) = move_both(vec![Ok(reply)], 0);
        assert_eq!(why(moved), (Silence::Busy, Some(1_800_000)), "{status}");
        assert_eq!((took, asked), (0, 1), "{status}");
    }
    // It takes the request and never answers.
    let silent = vec![Err(TransportError::Timeout("read timed out".into()))];
    let (moved, took, asked) = move_both(silent, 120_000);
    assert_eq!(why(moved), (Silence::Busy, None));
    assert_eq!((took, asked), (120_000, 1));
    // There is no connection.
    let away = vec![Err(TransportError::Connect("connection refused".into()))];
    let (moved, took, asked) = move_both(away, 0);
    assert_eq!(why(moved), (Silence::Unreachable, None));
    assert_eq!((took, asked), (0, 1));
}

#[test]
fn a_move_remembers_the_provider_and_one_without_a_credential_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let transport = Arc::new(FakeTransport::new());
    transport.route("/v1/models", listing(&["claude-opus-5.7"]));
    transport.route("/v1/messages", answer());
    let moved = switch(
        &root,
        "claude-opus-5.7",
        vec![LaneName::Inner],
        transport.clone(),
    )
    .unwrap();
    assert_eq!(moved[0].from.as_deref(), Some("claude-opus-5.6"));
    assert_eq!(moved[0].from_provider.as_deref(), Some("anthropic"));

    let before = std::fs::read_to_string(root.join("agent.json")).unwrap();
    let err = models::switch_lanes(
        &root,
        &Bundle::load(&root).unwrap().agent,
        &Switch {
            lanes: vec![LaneName::Inner],
            provider: "minimax".into(),
            model: "MiniMax-M2.5".into(),
        },
        &creds(),
        transport,
        Arc::new(ManualClock::new(1_000)),
        Arc::new(RecordingSleeper::default()),
        &SecretRedactor::new(),
        &MemorySink::default(),
    )
    .unwrap_err();
    assert!(
        matches!(&err, SwitchError::NoCredential { provider } if provider == "minimax"),
        "{err:?}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("agent.json")).unwrap(),
        before
    );
}

#[test]
fn a_model_the_listing_lacks_is_refused_before_it_is_asked_anything() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let transport = Arc::new(FakeTransport::new());
    transport.route(
        "/v1/models",
        listing(&["claude-opus-5.6", "claude-opus-5.7"]),
    );
    let err = switch(
        &root,
        "claude-opus-5.9",
        vec![LaneName::Outward],
        transport.clone(),
    )
    .unwrap_err();
    match err {
        SwitchError::NotOffered { close, .. } => {
            assert_eq!(close.len(), 2, "{close:?}");
        }
        other => panic!("{other:?}"),
    }
    assert!(message_requests(&transport).is_empty());
    let after = std::fs::read_to_string(root.join("agent.json")).unwrap();
    assert_eq!(after, AGENT_JSON);
}

/// Edits agent.json when the test request goes out, as a person might while it runs.
struct EditsMidTest {
    inner: FakeTransport,
    path: PathBuf,
}

impl HttpTransport for EditsMidTest {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        if req.url.contains("/v1/messages") {
            std::fs::write(&self.path, AGENT_JSON.replace("\"high\"", "\"low\"")).unwrap();
        }
        self.inner.send(req)
    }
}

#[test]
fn an_edit_made_while_the_test_runs_is_kept_and_nothing_is_written_over_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let inner = FakeTransport::new();
    inner.route(
        "/v1/models",
        listing(&["claude-opus-5.6", "claude-opus-5.7"]),
    );
    inner.route("/v1/messages", answer());
    let transport = Arc::new(EditsMidTest {
        inner,
        path: root.join("agent.json"),
    });
    let err = switch(&root, "claude-opus-5.7", vec![LaneName::Outward], transport).unwrap_err();
    assert_eq!(err, SwitchError::ChangedMeanwhile);
    let after = std::fs::read_to_string(root.join("agent.json")).unwrap();
    assert_eq!(after, AGENT_JSON.replace("\"high\"", "\"low\""));
}

#[derive(Default)]
struct Capturing {
    seen: std::sync::Mutex<Vec<ouro_core::ModelRequest>>,
}

impl ouro_core::ModelExecutor for Capturing {
    fn complete(
        &self,
        r: &ouro_core::ModelRequest,
        c: &ouro_core::CancelToken,
    ) -> Result<ouro_core::ModelStream, ouro_core::ModelError> {
        self.seen.lock().unwrap().push(r.clone());
        ouro_daemon::SyntheticModel.complete(r, c)
    }
}

impl Capturing {
    fn last_said(&self) -> String {
        let seen = self.seen.lock().unwrap();
        format!("{:?}", seen.last().unwrap().messages)
    }
}

#[test]
fn a_later_release_is_told_to_a_family_turn_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("teller.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(
        root.join("agent.json"),
        json!({
            "name": "teller",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "I keep promises.").unwrap();
    let d = ouro_daemon::Daemon::open(&root).unwrap();
    d.set_newer_models(vec![models::Newer {
        provider: "synthetic".into(),
        model: "synthetic-2".into(),
        lanes: vec![(LaneName::Outward, "synthetic-1".into())],
    }]);
    let model = Capturing::default();
    let turn = |session: &str, trust: ouro_core::Trust| {
        let mut req = ouro_daemon::TurnRequest::new(session, "hello");
        req.trust = trust;
        d.run_turn(&req, &model).unwrap();
        model.last_said()
    };
    assert!(!turn("a", ouro_core::Trust::Friend).contains("New model news"));
    let told = turn("b", ouro_core::Trust::Family);
    assert!(told.contains("New model news"), "{told}");
    assert!(told.contains("ouro-v2 models --use synthetic-2"), "{told}");
    assert!(!turn("c", ouro_core::Trust::Family).contains("New model news"));
    let kept = std::fs::read_to_string(root.join("state").join(models::TOLD_FILE)).unwrap();
    assert!(kept.contains("synthetic/synthetic-2"), "{kept}");
}
