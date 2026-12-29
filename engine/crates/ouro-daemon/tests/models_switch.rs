//! `ouro-v2 models`: what an agent's own credential lists, which models are later releases of its
//! lanes', and a switch that writes agent.json only after the new model answers on each lane.

use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::MemorySink;
use ouro_core::{Effort, ManualClock};
use ouro_daemon::credentials::{CredentialManager, MemoryKeychain};
use ouro_daemon::models::{self, Switch, SwitchError};
use ouro_daemon::providers;
use ouro_mind::{Bundle, LaneName};
use ouro_providers::{
    BuildContext, FakeResponse, FakeTransport, HttpRequest, HttpResponse, HttpTransport,
    TransportError,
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
        Arc::new(ManualClock::new(1_000)),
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
        SwitchError::TestFailed { lane, error } => {
            assert_eq!(*lane, LaneName::Outward);
            assert!(error.contains("effort high is not supported"), "{error}");
        }
        other => panic!("{other:?}"),
    }
    assert!(err.to_string().contains("`outward` lane's test request"));
    let after = std::fs::read_to_string(root.join("agent.json")).unwrap();
    assert_eq!(after, AGENT_JSON);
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

/// Follows a script: each request takes the next step, which calls a tool or, once the script is
/// out, says it is done.
struct Scripted {
    script: std::sync::Mutex<std::collections::VecDeque<(&'static str, Value)>>,
    seen: std::sync::Mutex<Vec<ouro_core::ModelRequest>>,
}

impl Scripted {
    fn new(script: Vec<(&'static str, Value)>) -> Self {
        Self {
            script: std::sync::Mutex::new(script.into()),
            seen: std::sync::Mutex::default(),
        }
    }

    fn efforts(&self) -> Vec<Option<Effort>> {
        self.seen.lock().unwrap().iter().map(|r| r.effort).collect()
    }
}

impl ouro_core::ModelExecutor for Scripted {
    fn complete(
        &self,
        r: &ouro_core::ModelRequest,
        _: &ouro_core::CancelToken,
    ) -> Result<ouro_core::ModelStream, ouro_core::ModelError> {
        use ouro_core::{ContentBlock, ModelEvent, StopReason};
        let mut seen = self.seen.lock().unwrap();
        seen.push(r.clone());
        let id = format!("call_{}", seen.len());
        let events = match self.script.lock().unwrap().pop_front() {
            Some((name, input)) => vec![
                Ok(ModelEvent::Block(ContentBlock::tool_use(id, name, input))),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ],
            None => vec![
                Ok(ModelEvent::TextDelta("done".into())),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ],
        };
        Ok(Box::new(events.into_iter()))
    }
}

fn thinker(dir: &Path, provider: &str, model: &str) -> ouro_daemon::Daemon {
    let root = dir.join("thinker.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    let lane = json!({"provider": provider, "model": model, "effort": "low"});
    let agent = json!({"name": "thinker", "outward": lane, "inner": lane});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "I keep promises.").unwrap();
    ouro_daemon::Daemon::open(&root).unwrap()
}

fn pip_asks(d: &ouro_daemon::Daemon, model: &Scripted) -> String {
    let mut req = ouro_daemon::TurnRequest::new("pip", "A two-line puzzle.");
    req.trust = ouro_core::Trust::Family;
    d.run_turn(&req, model).unwrap();
    format!("{:?}", model.seen.lock().unwrap().last().unwrap().messages)
}

#[test]
fn a_turn_can_raise_its_own_effort() {
    let dir = tempfile::tempdir().unwrap();
    let d = thinker(dir.path(), "synthetic", "synthetic-1");
    let model = Scripted::new(vec![
        ("set_effort", json!({"effort": "high"})),
        ("list_skills", json!({})),
        ("set_effort", json!({"effort": "medium", "for": "turn"})),
        ("list_skills", json!({})),
        ("set_effort", json!({"effort": "sideways"})),
    ]);
    let said = pip_asks(&d, &model);
    assert!(
        said.contains(
            "Effort is high for your next step on synthetic-1. Then it goes back to what it was."
        ),
        "{said}"
    );
    let (low, medium, high) = (Some(Effort::Low), Some(Effort::Medium), Some(Effort::High));
    assert_eq!(model.efforts(), [low, high, low, medium, medium, medium]);
}

#[test]
fn the_next_turn_starts_from_the_lanes_setting() {
    let dir = tempfile::tempdir().unwrap();
    let d = thinker(dir.path(), "synthetic", "synthetic-1");
    let model = Scripted::new(vec![(
        "set_effort",
        json!({"effort": "high", "for": "turn"}),
    )]);
    pip_asks(&d, &model);
    pip_asks(&d, &model);
    let low = Some(Effort::Low);
    assert_eq!(model.efforts(), [low, Some(Effort::High), low]);
}

#[test]
fn a_model_without_effort_says_so() {
    // The second model may have one, but its provider's requests carry none.
    for (provider, name) in [("openai", "gpt-4o"), ("minimax", "MiniMax-M3")] {
        let dir = tempfile::tempdir().unwrap();
        let d = thinker(dir.path(), provider, name);
        let model = Scripted::new(vec![("set_effort", json!({"effort": "high"}))]);
        let said = pip_asks(&d, &model);
        let none = format!("{name} has no effort setting");
        assert!(said.contains(&none), "{said}");
        assert_eq!(model.efforts(), [Some(Effort::Low); 2]);
    }
}

/// Pip's agent raises its effort and starts a child, which lowers its own.
struct TwoMinds(std::sync::Mutex<Vec<(bool, Option<Effort>, bool)>>);

impl ouro_core::ModelExecutor for TwoMinds {
    fn complete(
        &self,
        r: &ouro_core::ModelRequest,
        _: &ouro_core::CancelToken,
    ) -> Result<ouro_core::ModelStream, ouro_core::ModelError> {
        use ouro_core::{ContentBlock, ModelEvent, StopReason};
        let child = format!("{:?}", r.messages[0]).contains("Look at Kit's list.");
        let offered = r.tools.iter().any(|t| t.name == "set_effort");
        let mut seen = self.0.lock().unwrap();
        seen.push((child, r.effort, offered));
        let nth = seen.iter().filter(|(who, ..)| *who == child).count();
        let call = match (child, nth) {
            (false, 1) => Some(("set_effort", json!({"effort": "high", "for": "turn"}))),
            (false, 2) => Some(("subagent_spawn", json!({"task": "Look at Kit's list."}))),
            (true, 1) => Some(("set_effort", json!({"effort": "medium", "for": "turn"}))),
            _ => None,
        };
        let events = match call {
            Some((name, input)) => vec![
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    format!("call_{}", seen.len()),
                    name,
                    input,
                ))),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ],
            None => vec![
                Ok(ModelEvent::TextDelta("done".into())),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ],
        };
        Ok(Box::new(events.into_iter()))
    }
}

#[test]
fn a_childs_effort_is_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let d = thinker(dir.path(), "synthetic", "synthetic-1");
    let model = Arc::new(TwoMinds(std::sync::Mutex::default()));
    let mut req = ouro_daemon::TurnRequest::new("pip", "Have Kit's list looked at.");
    req.trust = ouro_core::Trust::Family;
    d.run_turn_arc(&req, model.clone()).unwrap();
    let efforts = |child: bool| -> Vec<Option<Effort>> {
        let seen = model.0.lock().unwrap();
        let theirs = seen.iter().filter(|(who, ..)| *who == child);
        theirs.map(|(_, effort, _)| *effort).collect()
    };
    let give_up = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while efforts(true).len() < 2 {
        assert!(std::time::Instant::now() < give_up, "{:?}", efforts(true));
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let (low, medium, high) = (Some(Effort::Low), Some(Effort::Medium), Some(Effort::High));
    assert_eq!(efforts(true), [low, medium]);
    let own = efforts(false);
    assert_eq!(own[0], low);
    assert!(own[1..].iter().all(|effort| *effort == high), "{own:?}");
    assert!(model.0.lock().unwrap().iter().all(|(.., offered)| *offered));
}
