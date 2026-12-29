//! `ouro-v2 models`: what an agent's own credential lists, which models are later releases of its
//! lanes', and a switch that writes agent.json only after the new model answers on each lane.

use ouro_core::ManualClock;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::MemorySink;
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
    switch_waiting(root, model, lanes, transport).0
}

/// [`switch`], and how long it waited for the provider.
fn switch_waiting(
    root: &Path,
    model: &str,
    lanes: Vec<LaneName>,
    transport: Arc<dyn HttpTransport>,
) -> (Result<Vec<models::Moved>, SwitchError>, u64) {
    let clock = Arc::new(ManualClock::new(1_000));
    let sleeper = Arc::new(RecordingSleeper::advancing(clock.clone()));
    let agent = Bundle::load(root).unwrap().agent;
    let moved = models::switch_lanes(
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
        sleeper.clone(),
        &SecretRedactor::new(),
        &MemorySink::default(),
    );
    (moved, sleeper.total_ms())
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
        SwitchError::TestFailed { lane, error, cause } => {
            assert_eq!((*lane, *cause), (LaneName::Outward, Silence::Refused));
            assert!(error.contains("effort high is not supported"), "{error}");
        }
        other => panic!("{other:?}"),
    }
    assert!(err.to_string().contains("`outward` lane's test request"));
    let after = std::fs::read_to_string(root.join("agent.json")).unwrap();
    assert_eq!(after, AGENT_JSON);
}

#[test]
fn a_busy_provider_is_waited_out_and_one_that_stays_busy_or_away_says_which() {
    let both = || vec![LaneName::Outward, LaneName::Inner];
    let busy = || FakeResponse::new(429, "busy").with_header("retry-after", "5");
    let listed = || {
        let transport = Arc::new(FakeTransport::new());
        transport.route("/v1/models", listing(&["claude-opus-5.7"]));
        transport
    };
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());

    // Busy for good: nothing is written.
    let transport = listed();
    transport.route("/v1/messages", busy());
    let (moved, waited) = switch_waiting(&root, "claude-opus-5.7", both(), transport);
    let Err(SwitchError::TestFailed { cause, .. }) = moved else {
        panic!("{moved:?}")
    };
    assert_eq!(cause, Silence::Busy);
    assert!((5_000..=120_000).contains(&waited), "{waited}");

    // No connection: said at once.
    let transport = listed();
    transport.push_error(TransportError::Connect("connection refused".into()));
    let (moved, waited) = switch_waiting(&root, "claude-opus-5.7", both(), transport);
    let Err(SwitchError::TestFailed { cause, .. }) = moved else {
        panic!("{moved:?}")
    };
    assert_eq!((cause, waited), (Silence::Unreachable, 0));
    let after = std::fs::read_to_string(root.join("agent.json")).unwrap();
    assert_eq!(after, AGENT_JSON);

    // Busy for a moment, on the second lane: both move.
    let transport = listed();
    transport.push(answer()).push(busy()).push(answer());
    let (moved, waited) = switch_waiting(&root, "claude-opus-5.7", both(), transport.clone());
    assert_eq!(moved.unwrap().len(), 2);
    assert!((5_000..10_000).contains(&waited), "{waited}");
    assert_eq!(message_requests(&transport).len(), 3);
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
