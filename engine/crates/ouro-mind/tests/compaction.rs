#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use ouro_core::{
    CompactionKind, ContentBlock, Message, ModelError, ModelEvent, Role, StopReason, ToolContext,
};
use ouro_mind::testing::{LoggedSink, RecordingTools, ScriptedModel, new_log, tool_context};
use ouro_mind::{
    BEFORE_TRIM_TOOLS, CompactionConfig, CompactionContext, CompactionError, Compactor,
    ContextBudget, FallbackReason, FileTranscriptSink, FlushOutcome, MemoryTranscriptSink,
    TranscriptError, TranscriptSink,
};
use std::collections::HashSet;
use tempfile::tempdir;

const WINDOW: usize = 2_000;

fn config() -> CompactionConfig {
    let mut c = CompactionConfig::new(
        "outward",
        "model-a",
        ContextBudget::new(WINDOW, 0.72, 0.92, 200),
    );
    c.summary_max_tokens = 200;
    c.flush_max_tokens = 100;
    c
}

fn tools() -> RecordingTools {
    RecordingTools::new(&[
        "desk_record_write",
        "arc_upsert",
        "friend_note_write",
        "shell",
        "read_file",
    ])
}

fn filler(n: usize) -> String {
    "lorem ipsum ".repeat(n / 12 + 1)[..n].to_string()
}

/// One finished turn: user text, tool call, tool result, assistant answer.
fn turn(i: usize, user_bytes: usize, result_bytes: usize) -> Vec<Message> {
    vec![
        Message::user_text(format!(
            "turn-{i} please edit src/mod{i}.rs for obl-{i:04} at 2026-01-01T00:{:02}:00Z {}",
            i % 60,
            filler(user_bytes)
        )),
        Message::assistant(vec![ContentBlock::tool_use(
            format!("t{i}"),
            "read_file",
            serde_json::json!({"path": format!("src/mod{i}.rs")}),
        )]),
        Message::user(vec![ContentBlock::tool_result(
            format!("t{i}"),
            filler(result_bytes),
            false,
        )]),
        Message::assistant_text(format!("done {i}")),
    ]
}

fn session_of(turns: usize) -> Vec<Message> {
    let mut s: Vec<Message> = (0..turns).flat_map(|i| turn(i, 200, 400)).collect();
    s.push(Message::user_text("current question"));
    s
}

fn summaries(session: &[Message]) -> Vec<(CompactionKind, Option<String>, String)> {
    session
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::CompactionSummary { kind, model, text } => {
                Some((*kind, model.clone(), text.clone()))
            }
            _ => None,
        })
        .collect()
}

/// Every ToolUse has its ToolResult later and every ToolResult has its ToolUse earlier.
fn assert_coherent(session: &[Message]) {
    let mut open: HashSet<String> = HashSet::new();
    for m in session {
        for b in &m.content {
            match b {
                ContentBlock::ToolUse { id, .. } => {
                    open.insert(id.clone());
                }
                ContentBlock::ToolResult { tool_use_id, .. } => {
                    assert!(open.remove(tool_use_id), "orphan tool_result {tool_use_id}");
                }
                _ => {}
            }
        }
    }
    assert!(open.is_empty(), "tool_use without result: {open:?}");
}

fn run(
    model: &ScriptedModel,
    session: &mut Vec<Message>,
    sink: &dyn TranscriptSink,
    available: bool,
) -> Result<ouro_mind::CompactionReport, CompactionError> {
    let tools = tools();
    run_with(model, &tools, config(), session, sink, available)
}

fn run_with(
    model: &ScriptedModel,
    tools: &RecordingTools,
    cfg: CompactionConfig,
    session: &mut Vec<Message>,
    sink: &dyn TranscriptSink,
    available: bool,
) -> Result<ouro_mind::CompactionReport, CompactionError> {
    let tctx: ToolContext = tool_context();
    let mut ctx = CompactionContext::new(&tctx, sink);
    ctx.provider_available = available;
    Compactor::new(model, tools, cfg).compact(session, &ctx)
}

fn summary_calls(model: &ScriptedModel) -> usize {
    model
        .requests()
        .iter()
        .filter(|r| r.tools.is_empty())
        .count()
}

#[test]
fn below_the_soft_threshold_nothing_happens() {
    let model = ScriptedModel::echo();
    let sink = MemoryTranscriptSink::new();
    let mut s = session_of(3);
    let before = s.clone();
    let r = run(&model, &mut s, &sink, true).unwrap();
    assert!(!r.triggered && r.passes.is_empty());
    assert_eq!((s, model.call_count(), sink.stored().len()), (before, 0, 0));
}

#[test]
fn before_trim_flush_precedes_every_trim_with_restricted_tools() {
    let log = new_log();
    let model = ScriptedModel::echo().with_log(log.clone());
    let tools = tools().with_log(log.clone());
    let sink = LoggedSink::new(log.clone());
    let mut s = session_of(12);
    let r = run_with(&model, &tools, config(), &mut s, &sink, true).unwrap();
    assert!(r.triggered && !r.passes.is_empty());

    let events = log.lock().unwrap().clone();
    let mut expected = Vec::new();
    for _ in &r.passes {
        expected.extend([
            "sink:compaction",
            "model:flush",
            "tool:desk_record_write",
            "model:summary",
        ]);
    }
    let compaction_events: Vec<_> = events
        .iter()
        .filter(|e| !e.starts_with("sink:truncation"))
        .cloned()
        .collect();
    assert_eq!(compaction_events, expected);

    for req in model.requests().iter().filter(|r| !r.tools.is_empty()) {
        let names: Vec<_> = req.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, BEFORE_TRIM_TOOLS.to_vec());
    }
    for pass in &r.passes {
        assert_eq!(pass.flush.outcome, FlushOutcome::Executed);
        assert_eq!(pass.flush.executed, vec!["desk_record_write"]);
        assert_eq!(pass.flush.refused.len(), 1);
        assert_eq!(pass.flush.refused[0].name, "shell");
        assert!(pass.flush.refused[0].reason.contains("not allowed"));
    }
    let executed: Vec<_> = tools.executed().iter().map(|c| c.name.clone()).collect();
    assert!(
        executed.iter().all(|n| n == "desk_record_write"),
        "shell must never run: {executed:?}"
    );
}

#[test]
fn flush_runs_even_when_the_model_has_nothing_to_save() {
    let model = ScriptedModel::new(Box::new(|req, _| {
        let text = if req.tools.is_empty() {
            "summary of the span"
        } else {
            "nothing new"
        };
        Ok(vec![
            ModelEvent::TextDelta(text.into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ])
    }));
    let sink = MemoryTranscriptSink::new();
    let mut s = session_of(12);
    let r = run(&model, &mut s, &sink, true).unwrap();
    assert!(!r.passes.is_empty());
    assert_eq!(model.call_count(), 2 * r.passes.len());
    assert_eq!(r.passes[0].flush.outcome, FlushOutcome::Executed);
    assert!(r.passes[0].flush.executed.is_empty());
}

#[test]
fn raw_span_is_persisted_before_it_leaves_and_never_split() {
    let model = ScriptedModel::echo();
    let sink = MemoryTranscriptSink::new();
    let original = session_of(12);
    let mut s = original.clone();
    let r = run(&model, &mut s, &sink, true).unwrap();
    assert_coherent(&s);
    assert_eq!(s.last().unwrap().text(), "current question");
    assert_eq!(s[0].role, Role::User);
    assert!(r.tokens_after < r.tokens_before);

    let stored = sink.stored();
    assert_eq!(stored.len(), r.passes.len());
    let first = &stored[0].1;
    assert_eq!(
        first.as_slice(),
        &original[..r.passes[0].end],
        "the persisted span is the oldest span, verbatim"
    );
    assert_eq!(r.passes[0].start, 0);
    assert_eq!(r.passes[0].transcript, stored[0].0);
}

#[test]
fn llm_summary_preserves_file_paths_and_obligation_ids() {
    let model = ScriptedModel::echo();
    let sink = MemoryTranscriptSink::new();
    let mut s = session_of(12);
    let r = run(&model, &mut s, &sink, true).unwrap();
    assert!(
        r.passes
            .iter()
            .all(|p| p.kind == CompactionKind::Llm && p.fallback.is_none())
    );
    let sums = summaries(&s);
    assert_eq!(sums[0].0, CompactionKind::Llm);
    assert_eq!(sums[0].1.as_deref(), Some("model-a"));
    assert!(sums[0].2.contains("src/mod0.rs") && sums[0].2.contains("obl-0000"));
    assert!(sums[0].2.contains("Raw transcript: state/sessions/"));
}

#[test]
fn summary_request_is_built_from_the_span_only() {
    let model = ScriptedModel::echo();
    let sink = MemoryTranscriptSink::new();
    let mut s = session_of(12);
    let r = run(&model, &mut s, &sink, true).unwrap();
    let req = model
        .requests()
        .into_iter()
        .find(|r| r.tools.is_empty())
        .unwrap();
    assert_eq!(req.messages.len(), 1);
    let text = req.messages[0].text();
    assert!(!text.contains("current question"));
    assert!(text.contains("turn-0 "));
    let last = r.passes[0].end;
    assert!(
        !text.contains(&format!("turn-{} ", last / 4 + 1)),
        "later turns must not leak into the request"
    );
}

#[test]
fn paths_and_obligations_a_terse_model_drops_are_appended_deterministically() {
    let model = ScriptedModel::new(Box::new(|req, _| {
        let text = if req.tools.is_empty() {
            "terse recap"
        } else {
            "ok"
        };
        Ok(vec![ModelEvent::TextDelta(text.into())])
    }));
    let sink = MemoryTranscriptSink::new();
    let mut s = session_of(12);
    run(&model, &mut s, &sink, true).unwrap();
    let text = &summaries(&s)[0].2;
    assert!(text.starts_with("[LLM COMPACTION SUMMARY"));
    assert!(text.contains("Files also referenced:") && text.contains("src/mod1.rs"));
    assert!(text.contains("Obligation ids also referenced:") && text.contains("obl-0001"));
}

#[test]
fn outage_429_falls_back_to_a_mechanical_summary_without_summary_calls() {
    for error in [
        ModelError::RateLimited {
            retry_after_ms: Some(1),
        },
        ModelError::QuotaExhausted("credits".into()),
        ModelError::Unavailable("503".into()),
    ] {
        let model = ScriptedModel::failing(error);
        let sink = MemoryTranscriptSink::new();
        let original = session_of(12);
        let mut s = original.clone();
        let r = run(&model, &mut s, &sink, true).unwrap();
        assert_eq!(
            summary_calls(&model),
            0,
            "no summarization request may reach the provider"
        );
        assert_eq!(
            model.call_count(),
            1,
            "only the first beforeTrim attempt discovers the outage"
        );
        assert_eq!(r.provider_calls, 1);
        assert!(matches!(
            r.passes[0].fallback,
            Some(FallbackReason::ProviderOutage(_))
        ));
        assert_eq!(
            r.passes[0].flush.outcome,
            FlushOutcome::SkippedProviderUnavailable
        );
        assert_assert_mechanical(&s, &sink, &original);
        assert_coherent(&s);
    }
}

fn assert_assert_mechanical(s: &[Message], sink: &MemoryTranscriptSink, original: &[Message]) {
    let sums = summaries(s);
    let (kind, model, text) = &sums[0];
    assert_eq!(
        (*kind, model.as_deref()),
        (CompactionKind::Mechanical, None)
    );
    assert!(text.contains("MECHANICAL COMPACTION SUMMARY"));
    assert!(text.contains("Messages replaced:"));
    assert!(text.contains("Time range: 2026-01-01T00:00:00Z .."));
    assert!(text.contains("read_file x"));
    assert!(text.contains("src/mod0.rs") && text.contains("obl-0000"));
    let stored = sink.stored();
    assert!(text.contains(&format!("Raw transcript: {}", stored[0].0)));
    assert_eq!(stored[0].1.as_slice(), &original[..stored[0].1.len()]);
}

#[test]
fn known_outage_spends_zero_provider_calls() {
    let model = ScriptedModel::echo();
    let sink = MemoryTranscriptSink::new();
    let original = session_of(12);
    let mut s = original.clone();
    let r = run(&model, &mut s, &sink, false).unwrap();
    assert_eq!((model.call_count(), r.provider_calls), (0, 0));
    assert_eq!(
        r.passes[0].flush.outcome,
        FlushOutcome::SkippedProviderUnavailable
    );
    assert_assert_mechanical(&s, &sink, &original);
}

#[test]
fn input_that_already_exceeds_the_model_limit_falls_back_without_calls() {
    let model = ScriptedModel::echo();
    let sink = MemoryTranscriptSink::new();
    let mut cfg = config();
    cfg.tool_output_cap_bytes = usize::MAX / 2;
    let mut s = vec![Message::user_text(format!(
        "turn-0 src/big.rs obl-9 {}",
        filler(4 * 3 * WINDOW)
    ))];
    s.extend(turn(1, 100, 100));
    s.push(Message::user_text("current question"));
    let tools = tools();
    let r = run_with(&model, &tools, cfg, &mut s, &sink, true).unwrap();
    assert_eq!(model.call_count(), 0);
    assert_eq!(
        r.passes[0].fallback,
        Some(FallbackReason::InputExceedsModelLimit)
    );
    assert_eq!(
        r.passes[0].flush.outcome,
        FlushOutcome::SkippedInputTooLarge
    );
    let (kind, _, text) = &summaries(&s)[0];
    assert_eq!(*kind, CompactionKind::Mechanical);
    assert!(text.contains("src/big.rs") && text.contains("obl-9"));
    assert_eq!(
        sink.stored()[0].1.len(),
        1,
        "the raw span is stored in full"
    );
    assert!(sink.stored()[0].1[0].text().len() > 4 * 3 * WINDOW);
}

#[test]
fn next_successful_compaction_resummarizes_mechanical_blocks_with_the_llm() {
    let sink = MemoryTranscriptSink::new();
    let mut s = session_of(12);
    run(
        &ScriptedModel::failing(ModelError::RateLimited {
            retry_after_ms: None,
        }),
        &mut s,
        &sink,
        true,
    )
    .unwrap();
    assert!(
        summaries(&s)
            .iter()
            .any(|(k, ..)| *k == CompactionKind::Mechanical)
    );

    let last = s.pop().unwrap();
    for i in 12..24 {
        s.extend(turn(i, 200, 400));
    }
    s.push(last);
    let model = ScriptedModel::echo();
    let r = run(&model, &mut s, &sink, true).unwrap();
    assert!(
        r.passes
            .iter()
            .any(|p| p.mechanical_inputs >= 1 && p.kind == CompactionKind::Llm)
    );
    let sums = summaries(&s);
    assert!(
        sums.iter().all(|(k, ..)| *k == CompactionKind::Llm),
        "{sums:?}"
    );
    assert!(
        sums[0].2.contains("src/mod0.rs"),
        "facts of the old mechanical block are carried into the LLM input"
    );
    assert_coherent(&s);
}

#[test]
fn bad_provider_answers_fall_back_instead_of_failing_the_turn() {
    type Case = (ScriptedModel, fn(&FallbackReason) -> bool);
    let cases: Vec<Case> = vec![
        (
            ScriptedModel::new(Box::new(|req, _| {
                if req.tools.is_empty() {
                    Ok(vec![ModelEvent::TextDelta("  ".into())])
                } else {
                    Ok(vec![])
                }
            })),
            |r| *r == FallbackReason::EmptySummary,
        ),
        (
            ScriptedModel::new(Box::new(|req, _| {
                if req.tools.is_empty() {
                    Err(ModelError::Invalid("bad".into()))
                } else {
                    Ok(vec![])
                }
            })),
            |r| matches!(r, FallbackReason::ProviderError(_)),
        ),
        (
            ScriptedModel::new(Box::new(|req, _| {
                if req.tools.is_empty() {
                    Err(ModelError::ContextOverflow("big".into()))
                } else {
                    Ok(vec![])
                }
            })),
            |r| *r == FallbackReason::InputExceedsModelLimit,
        ),
    ];
    for (model, check) in cases {
        let sink = MemoryTranscriptSink::new();
        let mut s = session_of(12);
        let r = run(&model, &mut s, &sink, true).unwrap();
        assert!(
            check(r.passes[0].fallback.as_ref().unwrap()),
            "{:?}",
            r.passes[0].fallback
        );
        assert_eq!(summaries(&s)[0].0, CompactionKind::Mechanical);
    }
}

#[test]
fn cancellation_leaves_history_untouched() {
    let model = ScriptedModel::failing(ModelError::Cancelled);
    let sink = MemoryTranscriptSink::new();
    let original = session_of(12);
    let mut s = original.clone();
    assert!(matches!(
        run(&model, &mut s, &sink, true),
        Err(CompactionError::Cancelled)
    ));
    assert_eq!(s, original);
}

struct FailingSink;

impl TranscriptSink for FailingSink {
    fn persist(&self, _: &str, _: &str, _: &[Message]) -> Result<String, TranscriptError> {
        Err(TranscriptError::Serialize("disk full".into()))
    }
}

#[test]
fn history_is_never_dropped_when_the_transcript_cannot_be_stored() {
    let model = ScriptedModel::echo();
    let original = session_of(12);
    let mut s = original.clone();
    let err = run(&model, &mut s, &FailingSink, true).unwrap_err();
    assert!(matches!(err, CompactionError::Transcript(_)));
    assert_eq!(s, original);
    assert_eq!(model.call_count(), 0);
}

#[test]
fn hard_bound_truncates_oversized_tool_output_with_byte_and_line_markers() {
    let model = ScriptedModel::echo();
    let sink = MemoryTranscriptSink::new();
    let huge: String = (0..4_000).map(|i| format!("line {i}\n")).collect();
    let mut s = vec![
        Message::user_text("start"),
        Message::assistant(vec![ContentBlock::tool_use(
            "big",
            "read_file",
            serde_json::json!({"path": "src/big.rs"}),
        )]),
        Message::user(vec![ContentBlock::tool_result("big", huge.clone(), false)]),
        Message::assistant_text("read it"),
        Message::user_text("current question"),
    ];
    let r = run(&model, &mut s, &sink, true).unwrap();
    assert_eq!(r.truncations.len(), 1);
    let t = &r.truncations[0];
    assert_eq!((t.original_bytes, t.original_lines), (huge.len(), 4_000));
    assert!(t.kept_bytes <= 2_048);
    let stored = sink.stored();
    assert_eq!(
        stored[0].1[0].content[0],
        ContentBlock::tool_result("big", huge, false),
        "raw output preserved before truncation"
    );
    assert!(r.tokens_after < WINDOW * 92 / 100);
    assert_coherent(&s);

    let marker_present = summaries(&s).iter().any(|(_, _, t)| t.contains("big")) || s.iter().any(|m| {
        m.content.iter().any(|b| matches!(b, ContentBlock::ToolResult { content, .. }
            if content.contains("truncated") && content.contains("bytes") && content.contains("lines")))
    });
    assert!(
        marker_present
            || summaries(&s)
                .iter()
                .any(|(_, _, t)| t.contains("src/big.rs"))
    );
}

#[test]
fn truncation_marker_is_visible_in_the_surviving_tool_result() {
    let model = ScriptedModel::echo();
    let sink = MemoryTranscriptSink::new();
    let huge: String = (0..2_000).map(|i| format!("row {i}\n")).collect();
    let mut s = vec![
        Message::user_text("start"),
        Message::assistant(vec![ContentBlock::tool_use(
            "big",
            "read_file",
            serde_json::json!({}),
        )]),
        Message::user(vec![ContentBlock::tool_result("big", huge, false)]),
    ];
    let mut cfg = config();
    cfg.max_passes = 0;
    let tools = tools();
    let r = run_with(&model, &tools, cfg, &mut s, &sink, true).unwrap();
    assert_eq!(r.truncations.len(), 1);
    let ContentBlock::ToolResult { content, .. } = &s[2].content[0] else {
        panic!()
    };
    assert!(
        content.contains("[... truncated")
            && content.contains("bytes and")
            && content.contains("lines of a")
    );
    assert!(content.contains("state/sessions/"));
    assert!(content.starts_with("row 0\n") && content.trim_end().ends_with("row 1999"));
}

#[test]
fn file_sink_writes_under_state_sessions_before_removal_and_is_idempotent() {
    let dir = tempdir().unwrap();
    let sink = FileTranscriptSink::for_bundle(dir.path());
    let model = ScriptedModel::echo();
    let original = session_of(12);
    let mut s = original.clone();
    let r = run(&model, &mut s, &sink, true).unwrap();
    let pointer = &r.passes[0].transcript;
    assert!(
        pointer.starts_with("state/sessions/session-1-compaction-") && pointer.ends_with(".jsonl")
    );
    let path = pointer
        .split('/')
        .fold(dir.path().to_path_buf(), |p, c| p.join(c));
    let lines: Vec<Message> = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.as_slice(), &original[..r.passes[0].end]);
    assert!(
        !std::fs::read_dir(dir.path().join("state").join("sessions"))
            .unwrap()
            .any(|e| { e.unwrap().file_name().to_string_lossy().ends_with(".tmp") })
    );
    let again = sink
        .persist("session-1", "compaction", &original[..r.passes[0].end])
        .unwrap();
    assert_eq!(&again, pointer);
}

struct Lcg(u64);

impl Lcg {
    fn next(&mut self, lo: usize, hi: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        lo + ((self.0 >> 33) as usize) % (hi - lo)
    }
}

fn sweep(seed: u64, model: ScriptedModel, available: bool) {
    let mut rng = Lcg(seed);
    let sink = MemoryTranscriptSink::new();
    let tools = tools();
    let mut s: Vec<Message> = Vec::new();
    let mut pushed_tokens = 0usize;
    let mut compactions = 0usize;
    for i in 0..250 {
        let t = turn(i, rng.next(40, 700), rng.next(20, 6_000));
        pushed_tokens += ouro_core::estimate_tokens(&t);
        let mut parts = t.into_iter();
        s.push(parts.next().unwrap());
        let r = run_with(&model, &tools, config(), &mut s, &sink, available).unwrap();
        compactions += r.passes.len();
        assert!(!s.is_empty(), "history wiped at turn {i} (seed {seed})");
        assert!(
            s.last().unwrap().text().starts_with(&format!("turn-{i} ")),
            "current user turn lost"
        );
        assert_eq!(s[0].role, Role::User);
        assert_coherent(&s[..s.len()]);
        assert!(
            ouro_core::estimate_tokens(&s) <= WINDOW,
            "window exceeded at turn {i}: {}",
            ouro_core::estimate_tokens(&s)
        );
        s.extend(parts);
    }
    assert!(pushed_tokens > 3 * WINDOW && compactions > 10);

    let stored: String = sink
        .stored()
        .iter()
        .flat_map(|(_, ms)| ms.iter().map(Message::text))
        .collect::<Vec<_>>()
        .join("\n");
    let kept: String = s.iter().map(Message::text).collect::<Vec<_>>().join("\n");
    for i in 0..250 {
        let marker = format!("turn-{i} ");
        assert!(
            stored.contains(&marker) || kept.contains(&marker),
            "{marker} vanished without a transcript (seed {seed})"
        );
    }
}

#[test]
fn sweep_of_250_tool_heavy_turns_never_empties_history_with_a_healthy_model() {
    for seed in [1, 7, 42, 1337] {
        sweep(seed, ScriptedModel::echo(), true);
    }
}

#[test]
fn sweep_survives_a_429_storm_and_a_known_outage() {
    for seed in [2, 99] {
        sweep(
            seed,
            ScriptedModel::failing(ModelError::RateLimited {
                retry_after_ms: None,
            }),
            true,
        );
        sweep(
            seed,
            ScriptedModel::failing(ModelError::QuotaExhausted("x".into())),
            false,
        );
    }
}

#[test]
fn sweep_with_a_terse_model_and_an_oversized_window_pressure() {
    let terse = || {
        ScriptedModel::new(Box::new(|req, _| {
            let text = if req.tools.is_empty() { "recap" } else { "ok" };
            Ok(vec![ModelEvent::TextDelta(text.into())])
        }))
    };
    for seed in [5, 11] {
        sweep(seed, terse(), true);
    }
}

#[test]
fn compaction_handles_inline_base64_media_without_premature_trigger_or_base64_leak() {
    // 1. One 200 KiB inline base64 image (~50k raw base64 tokens) must NOT blow past a 16k window
    //    and force compaction; it estimates ~1,600 tokens instead of raw base64 length.
    let marker_b64 = format!("UNIQUEB64MARKER{}", "Q".repeat(200_000));
    let data_url = format!("data:image/png;base64,{marker_b64}");
    let sink = MemoryTranscriptSink::new();
    let model = ScriptedModel::echo();
    let mut small_session = vec![
        Message::user(vec![
            ContentBlock::text("check this screenshot"),
            ContentBlock::media(data_url.clone(), "image/png", Some("shot.png".into())),
        ]),
        Message::assistant_text("looks good"),
    ];
    let realistic_cfg = CompactionConfig::new(
        "outward",
        "model-a",
        ContextBudget::new(16_000, 0.72, 0.92, 1_000),
    );
    let no_trigger = run_with(
        &model,
        &tools(),
        realistic_cfg,
        &mut small_session,
        &sink,
        true,
    )
    .unwrap();
    assert!(
        !no_trigger.triggered,
        "a single inline image must not falsely trigger compaction (tokens_before={})",
        no_trigger.tokens_before
    );
    assert!(
        no_trigger.tokens_before < 2_500,
        "expected bounded media token estimate, got {}",
        no_trigger.tokens_before
    );

    // 2. When compaction DOES trigger on a session carrying both user and tool-result images,
    //    neither render_span nor any model request receives raw base64 payloads!
    let mut big_session = vec![
        Message::user(vec![
            ContentBlock::text("first image"),
            ContentBlock::media(data_url.clone(), "image/png", Some("inbound.png".into())),
        ]),
        Message::assistant(vec![ContentBlock::tool_use(
            "v1",
            "view_image",
            serde_json::json!({"path": "shots/ui.png"}),
        )]),
        Message::user(vec![ContentBlock::tool_result_with_media(
            "v1",
            "Loaded shots/ui.png",
            false,
            vec![ContentBlock::media(
                data_url,
                "image/png",
                Some("shots/ui.png".into()),
            )],
        )]),
        Message::assistant_text("analyzed"),
    ];
    big_session.extend(session_of(12));

    let rendered = ouro_mind::extract::render_span(&big_session[..4]);
    assert!(
        !rendered.contains("UNIQUEB64MARKER"),
        "render_span leaked raw base64: {}",
        &rendered[..rendered.len().min(400)]
    );
    assert!(rendered.contains("[inline image/png"), "{rendered}");
    assert!(rendered.contains("inbound.png"), "{rendered}");
    assert!(rendered.contains("shots/ui.png"), "{rendered}");

    let seen_prompts = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sp = std::sync::Arc::clone(&seen_prompts);
    let spy_model = ScriptedModel::new(Box::new(move |req, _| {
        let joined: String = req
            .messages
            .iter()
            .map(Message::text)
            .collect::<Vec<_>>()
            .join("\n");
        sp.lock().unwrap().push(joined);
        Ok(vec![ModelEvent::TextDelta("compact summary".into())])
    }));
    let sink2 = MemoryTranscriptSink::new();
    let rep = run(&spy_model, &mut big_session, &sink2, true).unwrap();
    assert!(rep.triggered && !rep.passes.is_empty());
    let prompts = seen_prompts.lock().unwrap();
    assert!(!prompts.is_empty());
    for p in prompts.iter() {
        assert!(
            !p.contains("UNIQUEB64MARKER"),
            "compaction LLM prompt leaked raw base64!"
        );
    }
}

/// 2026-12-19: a compaction before a new turn cut a finished turn in two. The person's
/// question and the agent's first step went into the summary, which then listed the question
/// as still to answer, while the turn's later steps and its answer stayed in the window.
#[test]
fn a_finished_turn_is_summarized_whole_or_kept_whole() {
    for turns in 6..16 {
        for result_bytes in [300, 400, 700] {
            let model = ScriptedModel::echo();
            let sink = MemoryTranscriptSink::new();
            let mut s: Vec<Message> = (0..turns)
                .flat_map(|i| turn(i, 200, result_bytes))
                .collect();
            s.push(Message::user_text("current question"));
            run(&model, &mut s, &sink, true).unwrap();
            let after = s
                .iter()
                .rposition(|m| summary_text_of(m).is_some())
                .map_or(0, |i| i + 1);
            let first_kept = &s[after];
            assert!(
                first_kept.role == Role::User
                    && first_kept.tool_uses().is_empty()
                    && !first_kept
                        .content
                        .iter()
                        .any(|b| matches!(b, ContentBlock::ToolResult { .. })),
                "turns={turns} result_bytes={result_bytes}: the window resumes mid-turn at {first_kept:?}"
            );
            assert_coherent(&s);
        }
    }
}

fn summary_text_of(m: &Message) -> Option<&str> {
    m.content.iter().find_map(|b| match b {
        ContentBlock::CompactionSummary { text, .. } => Some(text.as_str()),
        _ => None,
    })
}
