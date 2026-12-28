//! Scenario 3: 100% provider 429 outage + non-LLM `/pause` + context trimming without the model.
//!
//! Proves:
//! - While every provider lane returns HTTP 429 (`ModelError::RateLimited`), an authorized
//!   friend/family `/pause` (or equivalent control phrase) succeeds with 0 provider calls,
//!   persists the pause flag in SQLite, broadcasts `sense.pause`, and halts proactive notices.
//! - A stranger cannot engage `/pause`.
//! - Trimming an overflowing session while the provider is 100% down (429) makes no provider
//!   call, keeps the newest messages word for word and the current user turn, keeps every tool
//!   call with its result, and adds no summary (docs/design/context.md).

use crate::prng::SimRng;
use crate::scenarios::{
    SignalRecorder, WAIT_TIMEOUT, check, connect_sense, fail_err, friend, inbound,
};
use crate::{Scenario, ScenarioReport, SimFailure};
use ouro_arc::ArcStore;
use ouro_core::exec::{
    CancelToken, Clock, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason, Trust,
};
use ouro_core::message::{ContentBlock, Message, Role};
use ouro_core::telemetry::NullSink;
use ouro_mind::context::drop_tool_outputs;
use ouro_mind::testing::RecordingTools;
use ouro_mind::{ContextBudget, trim_messages};
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::StaticFriends;
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::notice::{Notice, NoticeOutcome};
use ouro_sense_host::runner::CoreTurnRunner;
use ouro_sense_sdk::Capabilities;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const SCENARIO: Scenario = Scenario::ProviderOutagePauseTrim;

struct Toggle429Model {
    outage: AtomicBool,
    calls: AtomicUsize,
}

impl Toggle429Model {
    fn new(outage: bool) -> Arc<Self> {
        Arc::new(Self {
            outage: AtomicBool::new(outage),
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ModelExecutor for Toggle429Model {
    fn complete(
        &self,
        _request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if cancel.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.outage.load(Ordering::SeqCst) {
            return Err(ModelError::RateLimited {
                retry_after_ms: Some(30_000),
            });
        }
        let text = "Goals: keep state.".to_string();
        Ok(Box::new(
            vec![
                Ok(ModelEvent::TextDelta(text)),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ]
            .into_iter(),
        ))
    }
}

fn filler(n: usize) -> String {
    "alpha beta gamma delta ".repeat(n / 23 + 1)[..n].to_string()
}

fn assert_tool_coherence(session: &[Message]) -> Result<(), String> {
    let mut open = HashSet::<String>::new();
    for msg in session {
        for block in &msg.content {
            match block {
                ContentBlock::ToolUse { id, .. } => {
                    open.insert(id.clone());
                }
                ContentBlock::ToolResult { tool_use_id, .. } if !open.remove(tool_use_id) => {
                    return Err(format!("orphan tool_result `{tool_use_id}`"));
                }
                _ => {}
            }
        }
    }
    if open.is_empty() {
        Ok(())
    } else {
        Err(format!("unclosed tool_use ids: {open:?}"))
    }
}

pub fn run(seed: u64) -> Result<ScenarioReport, SimFailure> {
    let mut rng = SimRng::from_seed(SimRng::derive_seed(seed, SCENARIO.as_str()));
    let mut checks = 0u64;
    let mut faults = 0u64;

    let dir = tempfile::tempdir().map_err(|e| fail_err(seed, SCENARIO, "tempdir", e))?;
    std::fs::create_dir_all(dir.path().join("staging"))
        .map_err(|e| fail_err(seed, SCENARIO, "staging dir", e))?;
    let store =
        ArcStore::open_bundle(dir.path()).map_err(|e| fail_err(seed, SCENARIO, "open store", e))?;
    let clock = Arc::new(ManualClock::new(1_700_100_000_000));
    let model = Toggle429Model::new(true);
    faults += 1;

    // ---- Part A: 100% 429 outage + deterministic non-LLM /pause on real SenseHost ----
    let tools = Arc::new(RecordingTools::new(&[
        "desk_record_write",
        "friend_note_write",
        "read_file",
    ]));
    let runner = Arc::new(CoreTurnRunner::new(
        "sim-agent",
        "outward",
        "test-model",
        model.clone(),
        tools.clone(),
        Arc::new(store.clone()),
        Arc::new(NullSink),
    ));
    let mut cfg = HostConfig::new("sim-agent", MediaPolicy::new(&dir.path().join("staging")));
    cfg.senses = vec![SenseBinding::new(
        "chat",
        "tok-chat",
        vec![TransportBinding {
            transport: "chat-dm".into(),
            trust_ceiling: Trust::Family,
        }],
        true,
    )];
    let friends = StaticFriends(vec![friend("owner", Trust::Family, "chat-dm", "owner-ext")]);
    let host = Host::new(HostParts {
        config: cfg,
        store: store.clone(),
        friends: Arc::new(friends),
        runner,
        clock: clock.clone(),
        telemetry: Arc::new(NullSink),
    });

    let rec = Arc::new(SignalRecorder::default());
    let client = connect_sense(
        &host,
        "chat",
        "tok-chat",
        Capabilities::default(),
        rec.clone(),
    );
    check(
        seed,
        SCENARIO,
        client.wait_connected(WAIT_TIMEOUT),
        "sense connected during 429 outage",
        || "timed out waiting for handshake".into(),
        &mut checks,
    )?;

    // Stranger attempting /pause must NOT flip pause.
    client
        .send_inbound(&inbound(
            "chat-dm",
            "c-stranger",
            "unknown-ext",
            "str-pause",
            "/pause",
        ))
        .map_err(|e| fail_err(seed, SCENARIO, "stranger pause inbound", e))?;
    check(
        seed,
        SCENARIO,
        host.wait_idle(WAIT_TIMEOUT)
            && !host
                .notices()
                .is_paused()
                .map_err(|e| fail_err(seed, SCENARIO, "read paused flag", e))?,
        "stranger cannot engage non-LLM pause",
        || "pause was unexpectedly engaged by stranger".into(),
        &mut checks,
    )?;

    // Send ordinary owner messages during 100% 429 outage -> outage notice sent once, then deduped.
    // Each is marked to queue so it runs as its own turn: a follow-up with no mode would steer
    // the turn already running, and this checks one provider call per message.
    let burst = rng.gen_range(2, 5);
    for i in 0..burst {
        let mut msg = inbound(
            "chat-dm",
            "c-owner",
            "owner-ext",
            &format!("msg-{seed}-{i}"),
            &format!("status check {i}"),
        );
        msg.transport_meta = serde_json::json!({"mode": ouro_sense_host::steer::QUEUE_MODE});
        client
            .send_inbound(&msg)
            .map_err(|e| fail_err(seed, SCENARIO, "send owner msg during 429", e))?;
    }
    check(
        seed,
        SCENARIO,
        host.wait_idle(WAIT_TIMEOUT),
        "outage turns settled cleanly",
        || "timed out waiting for outage turns".into(),
        &mut checks,
    )?;
    let calls_before_pause = model.calls();
    check(
        seed,
        SCENARIO,
        calls_before_pause >= burst,
        "provider 429 errors were actually hit before pause",
        || format!("expected >= {burst} calls, got {calls_before_pause}"),
        &mut checks,
    )?;

    // Owner sends a deterministic pause phrase while provider is still 100% 429.
    let phrases = [
        "/pause",
        "pause",
        "stop checking in",
        "pause checking in",
        "stop checking on me",
    ];
    let pause_phrase = rng.pick(&phrases).copied().unwrap_or("/pause");
    let count_before_pause = rec.outbound_count();
    client
        .send_inbound(&inbound(
            "chat-dm",
            "c-owner",
            "owner-ext",
            &format!("pause-{seed}"),
            pause_phrase,
        ))
        .map_err(|e| fail_err(seed, SCENARIO, "send pause phrase", e))?;
    check(
        seed,
        SCENARIO,
        rec.wait_outbound(count_before_pause + 1, WAIT_TIMEOUT)
            && rec.wait_paused(true, WAIT_TIMEOUT)
            && host.wait_idle(WAIT_TIMEOUT),
        "non-LLM pause intercepted and broadcasted",
        || "pause ack or sense.pause notification missing".into(),
        &mut checks,
    )?;
    check(
        seed,
        SCENARIO,
        model.calls() == calls_before_pause,
        "non-LLM pause spent strictly 0 provider calls",
        || format!("before={calls_before_pause}, after={}", model.calls()),
        &mut checks,
    )?;
    check(
        seed,
        SCENARIO,
        host.notices()
            .is_paused()
            .map_err(|e| fail_err(seed, SCENARIO, "check paused flag", e))?,
        "pause flag persisted in SQLite",
        || "expected paused flag to be true".into(),
        &mut checks,
    )?;
    let proactive = host
        .notices()
        .admit(
            &Notice {
                channel: "chat-dm:c-owner".into(),
                dedupe_key: "heartbeat".into(),
                text: "proactive check-in".into(),
            },
            clock.now_ms(),
        )
        .map_err(|e| fail_err(seed, SCENARIO, "proactive notice while paused", e))?;
    check(
        seed,
        SCENARIO,
        proactive == NoticeOutcome::Paused,
        "proactive notices suppressed while paused",
        || format!("got {proactive:?}"),
        &mut checks,
    )?;

    client.shutdown();
    host.shutdown();

    // ---- Part B: trimming an overflowing session during the 429 outage needs no model ----
    let turns = rng.gen_range(10, 16);
    let mut session = Vec::<Message>::new();
    for i in 0..turns {
        session.push(Message::user_text(format!(
            "turn {i}: inspect src/engine/file_{i}.rs {}",
            filler(180)
        )));
        session.push(Message::assistant(vec![ContentBlock::tool_use(
            format!("call-{i}"),
            "read_file",
            serde_json::json!({"path": format!("src/engine/file_{i}.rs")}),
        )]));
        session.push(Message::user(vec![ContentBlock::tool_result(
            format!("call-{i}"),
            filler(360),
            false,
        )]));
        session.push(Message::assistant_text(format!("checked {i}")));
    }
    let current_question = format!("final user question for seed {seed}");
    session.push(Message::user_text(current_question.clone()));
    let mut original = session.clone();
    let calls_before_trim = model.calls();
    let current = session.len() - 1;
    let budget = ContextBudget::new(2_000, 20);
    let trim = trim_messages(&mut session, &budget, 2 * budget.context_window, current);
    // What old calls returned left first; every word before the cut has to be as it was.
    drop_tool_outputs(&mut original, trim.outputs_before, std::path::Path::new(""));
    faults += 1;

    check(
        seed,
        SCENARIO,
        trim.trimmed() && model.calls() == calls_before_trim,
        "an overflowing session is trimmed during the outage with 0 provider calls",
        || format!("trim={trim:?}, calls={}", model.calls() - calls_before_trim),
        &mut checks,
    )?;
    check(
        seed,
        SCENARIO,
        session[..] == original[trim.messages_dropped..]
            && session
                .last()
                .is_some_and(|m| m.role == Role::User && m.text() == current_question),
        "the newest messages and the current user turn stay word for word",
        || format!("session len={}, last={:?}", session.len(), session.last()),
        &mut checks,
    )?;
    check(
        seed,
        SCENARIO,
        assert_tool_coherence(&session).is_ok(),
        "ToolUse/ToolResult pairs stay strictly coherent after trimming",
        || assert_tool_coherence(&session).err().unwrap_or_default(),
        &mut checks,
    )?;
    check(
        seed,
        SCENARIO,
        session
            .iter()
            .flat_map(|m| &m.content)
            .all(|b| !matches!(b, ContentBlock::CompactionSummary { .. })),
        "nothing is summarized",
        || "a summary block was added".into(),
        &mut checks,
    )?;

    Ok(ScenarioReport {
        seed,
        scenario: SCENARIO.as_str().into(),
        checks_passed: checks,
        faults_injected: faults,
    })
}
