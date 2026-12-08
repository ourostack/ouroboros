//! Scenario 3: 100% provider 429 outage + non-LLM `/pause` + deterministic compaction fallback.
//!
//! Proves:
//! - While every provider lane returns HTTP 429 (`ModelError::RateLimited`), an authorized
//!   friend/family `/pause` (or equivalent control phrase) succeeds with 0 provider calls,
//!   persists the pause flag in SQLite, broadcasts `sense.pause`, and halts proactive notices.
//! - A stranger cannot engage `/pause`.
//! - During context overflow while the provider is 100% down (429), `ouro-mind::Compactor`
//!   persists the raw transcript, skips `beforeTrim` cleanly without failing the turn, and
//!   produces an explicitly marked `CompactionKind::Mechanical` summary (`model: None`,
//!   `fallback: Some(FallbackReason::ProviderOutage(_))`) preserving tool names, file paths,
//!   and obligation IDs — NEVER silently wiping history to `[]`.
//! - Once the 429 outage clears, a subsequent compaction pass re-summarizes the mechanical
//!   block with the LLM (`CompactionKind::Llm`).

use crate::prng::SimRng;
use crate::scenarios::{
    SignalRecorder, WAIT_TIMEOUT, check, connect_sense, fail_err, friend, inbound,
};
use crate::{Scenario, ScenarioReport, SimFailure};
use ouro_arc::ArcStore;
use ouro_core::exec::{
    CancelToken, Clock, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason, ToolContext, Trust,
};
use ouro_core::message::{CompactionKind, ContentBlock, Message, Role};
use ouro_core::telemetry::NullSink;
use ouro_mind::testing::RecordingTools;
use ouro_mind::{
    CompactionConfig, CompactionContext, Compactor, ContextBudget, FallbackReason, FlushOutcome,
    MemoryTranscriptSink,
};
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

const SCENARIO: Scenario = Scenario::ProviderOutagePauseCompaction;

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

    fn set_outage(&self, down: bool) {
        self.outage.store(down, Ordering::SeqCst);
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ModelExecutor for Toggle429Model {
    fn complete(
        &self,
        request: &ModelRequest,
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
        let is_flush = request
            .system
            .iter()
            .any(|s| s.text.contains("beforeTrim memory flush"));
        let text = if is_flush {
            "Flush acknowledged.".to_string()
        } else {
            "Goals: keep state. Files: src/engine/mod0.rs. Obligations: obl-0001.".to_string()
        };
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
        "arc_upsert",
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
    let burst = rng.gen_range(2, 5);
    for i in 0..burst {
        client
            .send_inbound(&inbound(
                "chat-dm",
                "c-owner",
                "owner-ext",
                &format!("msg-{seed}-{i}"),
                &format!("status check {i}"),
            ))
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

    // ---- Part B: Overflow compaction under 100% 429 outage -> explicit Mechanical fallback ----
    let turns = rng.gen_range(10, 16);
    let mut session = Vec::<Message>::new();
    let sample_file = format!("src/engine/mod{}.rs", seed % 17);
    let sample_obl = format!("obl-{:04}", seed % 9999);
    for i in 0..turns {
        let path = if i == 0 {
            sample_file.clone()
        } else {
            format!("src/engine/file_{i}.rs")
        };
        let obl = if i == 0 {
            sample_obl.clone()
        } else {
            format!("obl-{i:04}")
        };
        session.push(Message::user_text(format!(
            "turn {i}: inspect {path} for {obl} {}",
            filler(180)
        )));
        session.push(Message::assistant(vec![ContentBlock::tool_use(
            format!("call-{i}"),
            "read_file",
            serde_json::json!({"path": path}),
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

    let sink = MemoryTranscriptSink::new();
    let mut comp_cfg = CompactionConfig::new(
        "outward",
        "test-model",
        ContextBudget::new(2_000, 0.72, 0.92, 200),
    );
    comp_cfg.summary_max_tokens = 200;
    comp_cfg.flush_max_tokens = 100;
    let tctx = ToolContext {
        bundle_id: "sim-agent".into(),
        session_id: format!("sim-session-{seed}"),
        trust: Trust::Friend,
        approved: false,
        subagent_depth: 0,
    };
    let compactor = Compactor::new(model.as_ref(), tools.as_ref(), comp_cfg);
    let comp_ctx = CompactionContext::new(&tctx, &sink);

    let report = compactor
        .compact(&mut session, &comp_ctx)
        .map_err(|e| fail_err(seed, SCENARIO, "compact during 429 outage", e))?;
    faults += 1;

    check(
        seed,
        SCENARIO,
        report.triggered && !report.passes.is_empty(),
        "compaction triggered under overflow during 429 outage",
        || format!("report={report:?}"),
        &mut checks,
    )?;
    check(
        seed,
        SCENARIO,
        !session.is_empty()
            && session
                .last()
                .is_some_and(|m| m.role == Role::User && m.text() == current_question),
        "history never wiped to [] and current user turn preserved",
        || format!("session len={}, last={:?}", session.len(), session.last()),
        &mut checks,
    )?;
    check(
        seed,
        SCENARIO,
        assert_tool_coherence(&session).is_ok(),
        "ToolUse/ToolResult pairs stay strictly coherent after mechanical compaction",
        || assert_tool_coherence(&session).err().unwrap_or_default(),
        &mut checks,
    )?;
    check(
        seed,
        SCENARIO,
        !sink.stored().is_empty(),
        "raw transcript persisted before trimming",
        || "transcript sink was empty".into(),
        &mut checks,
    )?;

    let first_pass = &report.passes[0];
    check(
        seed,
        SCENARIO,
        first_pass.kind == CompactionKind::Mechanical
            && matches!(first_pass.fallback, Some(FallbackReason::ProviderOutage(_)))
            && first_pass.flush.outcome == FlushOutcome::SkippedProviderUnavailable,
        "explicit Mechanical fallback marked with ProviderOutage reason",
        || format!("pass={first_pass:?}"),
        &mut checks,
    )?;

    let mech_block = session
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            ContentBlock::CompactionSummary { kind, model, text }
                if *kind == CompactionKind::Mechanical =>
            {
                Some((model.clone(), text.clone()))
            }
            _ => None,
        });
    check(
        seed,
        SCENARIO,
        mech_block.as_ref().is_some_and(|(m, text)| {
            m.is_none()
                && text.contains(&sample_file)
                && text.contains(&sample_obl)
                && text.contains("read_file")
        }),
        "mechanical summary has model=None and preserves file path, obligation id, and tool name",
        || format!("mech_block={mech_block:?}"),
        &mut checks,
    )?;

    // Recovery: clear 429 outage, grow session again, prove next compaction re-summarizes Mechanical -> Llm!
    model.set_outage(false);
    for i in turns..(turns + 8) {
        session.push(Message::assistant_text(format!(
            "follow-up {i} {}",
            filler(260)
        )));
        session.push(Message::user_text(format!(
            "more context {i} {}",
            filler(220)
        )));
    }
    session.push(Message::user_text("post-recovery question"));
    let rec_ctx = CompactionContext::new(&tctx, &sink);
    let rec_report = compactor
        .compact(&mut session, &rec_ctx)
        .map_err(|e| fail_err(seed, SCENARIO, "compact after provider recovery", e))?;
    check(
        seed,
        SCENARIO,
        rec_report
            .passes
            .iter()
            .any(|p| p.kind == CompactionKind::Llm && p.mechanical_inputs >= 1),
        "post-outage compaction upgrades Mechanical summary to Llm summary",
        || format!("passes={:?}", rec_report.passes),
        &mut checks,
    )?;

    Ok(ScenarioReport {
        seed,
        scenario: SCENARIO.as_str().into(),
        checks_passed: checks,
        faults_injected: faults,
    })
}
