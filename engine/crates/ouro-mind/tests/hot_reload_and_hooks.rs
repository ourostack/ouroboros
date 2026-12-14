#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// The hook tests that run shell scripts are Unix-only; elsewhere their helpers go unused.
#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

//! Bundle hot-reload ([`Bundle::reload_if_changed`], [`BundleWatcher`]) and lifecycle hooks
//! (`turnStart`, `preToolUse`, `postToolUse`, `preCompact`, `turnEnd`) as a running agent meets
//! them: edits picked up without a restart, and hooks that steer a turn without ever stalling it.

mod common;

use common::{agent_json, v1_bundle, write};
use ouro_core::hooks::{HookEvent, HookResult, Hooks};
use ouro_core::policy::{MemoryApprovalStore, PolicyEngine};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::MemorySink;
use ouro_core::turn::{
    TurnConfig, TurnDeps, TurnOutcome, blocked_turn, run_turn, turn_end, turn_start,
};
use ouro_core::{
    CancelToken, ContentBlock, ManualClock, Message, ModelEvent, SeqRng, StopReason, ToolCall,
    ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, estimate_tokens,
};
use ouro_mind::bundle::{BUNDLE_RELOAD_REJECTED, BundleReload, BundleWatcher};
use ouro_mind::testing::{RecordingTools, ScriptedModel, tool_context};
use ouro_mind::{
    Bundle, BundleError, CompactionConfig, CompactionContext, Compactor, ContextBudget,
    MemoryTranscriptSink, Severity,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::{TempDir, tempdir};

// ---------------------------------------------------------------------------------------------
// Bundle hot-reload
// ---------------------------------------------------------------------------------------------

fn bundle_dir() -> (TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let root = dir.path().join("testagent.ouro");
    v1_bundle(&root, &agent_json());
    write(&root, "psyche/TACIT.md", "alpha");
    (dir, root)
}

fn tacit(bundle: &Bundle) -> &str {
    bundle
        .psyche
        .iter()
        .find(|f| f.name == "TACIT.md")
        .map(|f| f.content.as_str())
        .unwrap()
}

fn skill_names(bundle: &Bundle) -> Vec<&str> {
    bundle.skills.iter().map(|s| s.name.as_str()).collect()
}

#[test]
fn an_unchanged_bundle_is_not_read_again() {
    let (_d, root) = bundle_dir();
    let bundle = Bundle::load(&root).unwrap();
    assert!(bundle.reload_if_changed().unwrap().is_none());
    assert!(bundle.fingerprint().paths().any(|p| p == "psyche/TACIT.md"));
    let mut watcher = BundleWatcher::new(bundle);
    assert_eq!(watcher.check(), BundleReload::Unchanged);
    assert_eq!(watcher.check(), BundleReload::Unchanged);
}

#[test]
fn editing_tacit_reloads_the_bundle_even_within_one_timestamp_tick() {
    let (_d, root) = bundle_dir();
    let bundle = Bundle::load(&root).unwrap();
    // Same length, written at once: only the content tells the two versions apart.
    write(&root, "psyche/TACIT.md", "omega");
    let fresh = bundle
        .reload_if_changed()
        .unwrap()
        .expect("TACIT.md changed");
    assert_eq!((tacit(&bundle), tacit(&fresh)), ("alpha", "omega"));
    assert!(fresh.reload_if_changed().unwrap().is_none());

    let mut watcher = BundleWatcher::new(bundle);
    assert_eq!(
        watcher.check(),
        BundleReload::Reloaded {
            changed: vec!["psyche/TACIT.md".into()]
        }
    );
    assert_eq!(tacit(watcher.bundle()), "omega");
}

#[test]
fn adding_or_removing_a_skill_or_habit_reloads_the_bundle() {
    let (_d, root) = bundle_dir();
    let mut watcher = BundleWatcher::new(Bundle::load(&root).unwrap());
    write(&root, "skills/foo/SKILL.md", "# foo");
    assert_eq!(
        watcher.check(),
        BundleReload::Reloaded {
            changed: vec!["skills/foo/SKILL.md".into()]
        }
    );
    assert!(skill_names(watcher.bundle()).contains(&"foo"));

    std::fs::remove_file(root.join("habits/morning.md")).unwrap();
    assert_eq!(
        watcher.check(),
        BundleReload::Reloaded {
            changed: vec!["habits/morning.md".into()]
        }
    );
    assert!(watcher.bundle().habits.is_empty());
}

#[test]
fn files_the_harness_writes_as_it_runs_do_not_reload_the_bundle() {
    let (_d, root) = bundle_dir();
    let mut watcher = BundleWatcher::new(Bundle::load(&root).unwrap());
    write(&root, "friends/friend-2.json", r#"{"id":"friend-2"}"#);
    write(&root, "tasks/ongoing/c.md", "new task");
    write(&root, "state/sessions/s.json", "[]");
    write(&root, "skills/triage/notes.txt", "not a skill file");
    assert_eq!(watcher.check(), BundleReload::Unchanged);
}

#[test]
fn a_corrupt_agent_json_keeps_the_last_good_bundle_and_says_why() {
    let (_d, root) = bundle_dir();
    let bundle = Bundle::load(&root).unwrap();
    let mut watcher = BundleWatcher::new(bundle.clone());
    write(&root, "agent.json", "{ \"name\": \"testagent\", ");

    assert!(matches!(
        bundle.reload_if_changed(),
        Err(BundleError::InvalidJson { .. })
    ));
    let BundleReload::Rejected(why) = watcher.check() else {
        panic!("a corrupt agent.json must be rejected");
    };
    assert_eq!(why.code, BUNDLE_RELOAD_REJECTED);
    assert_eq!(why.severity, Severity::Warning);
    assert!(why.message.contains("agent.json"), "{}", why.message);
    assert!(why.message.contains("keeps running"), "{}", why.message);
    // The agent keeps its last good bundle, which now carries the warning.
    assert_eq!(watcher.bundle().agent.name, "testagent");
    assert_eq!(watcher.bundle().agent.phrases["tool"], vec!["on it"]);
    assert!(!watcher.bundle().has_errors());
    assert_eq!(watcher.rejection(), Some(&why));
    assert_eq!(
        watcher.bundle().diagnostic(BUNDLE_RELOAD_REJECTED),
        Some(&why)
    );
    // The same broken edit is not read, or reported, again.
    assert_eq!(watcher.check(), BundleReload::Unchanged);

    let mut fixed = agent_json();
    fixed["phrases"]["tool"] = json!(["right away"]);
    write(
        &root,
        "agent.json",
        &serde_json::to_string_pretty(&fixed).unwrap(),
    );
    assert!(matches!(watcher.check(), BundleReload::Reloaded { .. }));
    assert_eq!(watcher.bundle().agent.phrases["tool"], vec!["right away"]);
    assert_eq!(watcher.rejection(), None);
    assert!(
        watcher
            .bundle()
            .diagnostic(BUNDLE_RELOAD_REJECTED)
            .is_none()
    );
}

#[test]
fn an_edit_that_would_add_errors_is_rejected() {
    let (_d, root) = bundle_dir();
    let mut watcher = BundleWatcher::new(Bundle::load(&root).unwrap());
    let mut broken = agent_json();
    broken.as_object_mut().unwrap().remove("agentFacing");
    write(
        &root,
        "agent.json",
        &serde_json::to_string_pretty(&broken).unwrap(),
    );
    let BundleReload::Rejected(why) = watcher.check() else {
        panic!("an edit that removes a lane must be rejected");
    };
    assert!(why.message.contains("errors"), "{}", why.message);
    assert!(watcher.bundle().agent.inner.is_complete());
    assert!(!watcher.bundle().has_errors());
}

// ---------------------------------------------------------------------------------------------
// Hooks: the contract
// ---------------------------------------------------------------------------------------------

fn hooks(config: Value) -> Hooks {
    Hooks::from_json(&config.to_string(), Arc::new(SecretRedactor::new())).unwrap()
}

/// A native hook running `script` under `sh`, with `arg` as `$0`.
fn sh(event: &str, script: &str, arg: &Path) -> Value {
    json!({
        "event": event,
        "timeout_ms": 5000,
        "action": {"command": "/bin/sh", "args": ["-c", script, arg.to_string_lossy()]}
    })
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[cfg(unix)]
#[test]
fn hooks_receive_one_structured_json_object_on_stdin() {
    let dir = tempdir().unwrap();
    let native = dir.path().join("native.json");
    let claude = dir.path().join("claude.json");
    let set = hooks(json!({"hooks": [sh("preToolUse", "cat > \"$0\"", &native)]}));
    let out = set.run_in_session(
        "s-1",
        HookEvent::PreToolUse,
        "search",
        &json!({"query": "todo"}),
    );
    assert_eq!(out.blocked, None);
    let payload = read_json(&native);
    assert_eq!(payload["event"], "preToolUse");
    assert_eq!(payload["hook_event_name"], "PreToolUse");
    assert_eq!(payload["session_id"], "s-1");
    assert_eq!(payload["subject"], "search");
    assert_eq!(payload["tool_name"], "search");
    assert_eq!(payload["input"], json!({"query": "todo"}));
    assert_eq!(payload["tool_input"], json!({"query": "todo"}));

    // A Claude Code hooks file runs through the shell and reads the same object.
    let set = hooks(json!({"hooks": {"PostToolUse": [{
        "matcher": "search|read_.*",
        "hooks": [{"type": "command", "command": format!("cat > '{}'", claude.display())}]
    }]}}));
    set.run(
        HookEvent::PostToolUse,
        "search",
        &json!({"args": {"query": "todo"}, "content": "3 hits", "is_error": false}),
    );
    let payload = read_json(&claude);
    assert_eq!(payload["hook_event_name"], "PostToolUse");
    assert_eq!(payload["tool_name"], "search");
    assert_eq!(payload["tool_input"], json!({"query": "todo"}));
    assert_eq!(
        payload["tool_response"],
        json!({"content": "3 hits", "is_error": false})
    );
}

#[cfg(unix)]
#[test]
fn deny_with_a_reason_and_exit_2_block_the_tool() {
    let deny = hooks(
        json!({"hooks": {"PreToolUse": [{"matcher": "search", "hooks": [{
            "type": "command",
            "command": r#"echo '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"use the index instead"}}'"#
        }]}]}}),
    );
    let out = deny.run(HookEvent::PreToolUse, "search", &json!({}));
    assert_eq!(out.blocked.as_deref(), Some("use the index instead"));
    assert_eq!(out.runs[0].result, HookResult::Blocked);
    // The matcher is anchored: other tools pass.
    assert_eq!(
        deny.run(HookEvent::PreToolUse, "search_all", &json!({}))
            .blocked,
        None
    );

    let exit2 = hooks(json!({"hooks": [{
        "event": "preToolUse",
        "action": {"command": "/bin/sh", "args": ["-c", "echo 'no writes on main' >&2; exit 2"]}
    }]}));
    let out = exit2.run(HookEvent::PreToolUse, "search", &json!({}));
    assert_eq!(out.blocked.as_deref(), Some("no writes on main"));
}

#[cfg(unix)]
#[test]
fn a_hung_hook_times_out_without_stalling_and_its_policy_settles_it() {
    for (policy, blocked) in [("fail_open", false), ("fail_closed", true)] {
        let set = hooks(json!({"hooks": [{
            "event": "preToolUse",
            "timeout_ms": 200,
            "fail_policy": policy,
            "action": {"command": "/bin/sh", "args": ["-c", "sleep 30"]}
        }]}));
        let started = Instant::now();
        let out = set.run(HookEvent::PreToolUse, "search", &json!({}));
        assert!(started.elapsed() < Duration::from_secs(5), "{policy}");
        assert_eq!(out.runs[0].result, HookResult::TimedOut, "{policy}");
        assert_eq!(out.blocked.is_some(), blocked, "{policy}");
        if blocked {
            let reason = out.blocked.unwrap();
            assert!(reason.contains("timed out after 200 ms"), "{reason}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_hook_whose_child_holds_its_output_open_is_killed_with_the_child() {
    let dir = tempdir().unwrap();
    let marker = dir.path().join("still-running");
    let set = hooks(json!({"hooks": [{
        "event": "postToolUse",
        "timeout_ms": 200,
        "fail_policy": "fail_open",
        "action": {"command": "/bin/sh", "args": [
            "-c", "(sleep 1; touch \"$0\") & echo '{}'", marker.to_string_lossy()
        ]}
    }]}));
    let started = Instant::now();
    let out = set.run(HookEvent::PostToolUse, "search", &json!({}));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(out.runs[0].result, HookResult::TimedOut);
    let detail = out.runs[0].detail.clone().unwrap_or_default();
    assert!(detail.contains("kept its output open"), "{detail}");
    // The background child was killed with the hook's process group.
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!marker.exists(), "the hook's child outlived its timeout");
}

#[cfg(unix)]
#[test]
fn a_crashing_hook_fails_by_its_policy() {
    for (policy, blocked) in [("fail_open", false), ("fail_closed", true)] {
        let set = hooks(json!({"hooks": [{
            "event": "preToolUse",
            "fail_policy": policy,
            "action": {"command": "/bin/sh", "args": ["-c", "kill -SEGV $$"]}
        }]}));
        let out = set.run(HookEvent::PreToolUse, "search", &json!({}));
        assert_eq!(out.runs[0].result, HookResult::Failed, "{policy}");
        assert_eq!(out.blocked.is_some(), blocked, "{policy}");
    }
    // A hook that cannot start at all fails the same way.
    let set = hooks(json!({"hooks": [{
        "event": "preToolUse",
        "action": {"command": "/nonexistent/hook"}
    }]}));
    let out = set.run(HookEvent::PreToolUse, "search", &json!({}));
    assert!(out.blocked.unwrap().contains("cannot start"));
}

#[cfg(unix)]
#[test]
fn secrets_are_redacted_from_what_hooks_read_and_report() {
    const KEY: &str = "sk-ant-abcdefghijklmnop1234";
    let dir = tempdir().unwrap();
    let payload = dir.path().join("payload.json");
    let set = hooks(json!({"hooks": [
        sh("preToolUse", "cat > \"$0\"", &payload),
        {
            "event": "preToolUse",
            "action": {"command": "/bin/sh", "args": ["-c", format!("echo 'leaked {KEY}' >&2; exit 2")]}
        }
    ]}));
    let out = set.run(
        HookEvent::PreToolUse,
        "search",
        &json!({"header": format!("Authorization: Bearer {KEY}")}),
    );
    let seen = std::fs::read_to_string(&payload).unwrap();
    assert!(!seen.contains(KEY) && seen.contains("[REDACTED"), "{seen}");
    let reason = out.blocked.unwrap();
    assert!(!reason.contains(KEY), "{reason}");
    for run in &out.runs {
        let event = serde_json::to_string(&run.telemetry("engine", 0).attrs).unwrap();
        assert!(!event.contains(KEY), "{event}");
    }
}

// ---------------------------------------------------------------------------------------------
// Hooks in a turn
// ---------------------------------------------------------------------------------------------

struct Search {
    ran: Mutex<Vec<Value>>,
}

impl ToolExecutor for Search {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![ToolDescriptor::new("search", "searches notes", json!({}))]
    }

    fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
        self.ran.lock().unwrap().push(call.input.clone());
        ToolOutcome::ok("3 hits")
    }
}

struct Turn {
    model: ScriptedModel,
    tools: Search,
    hooks: Hooks,
    policy: PolicyEngine,
    approvals: MemoryApprovalStore,
    sink: MemorySink,
    redactor: Arc<SecretRedactor>,
    clock: ManualClock,
    rng: SeqRng,
    cancel: CancelToken,
}

impl Turn {
    /// A model that searches once, then answers.
    fn new(hooks: Hooks) -> Self {
        Self {
            model: ScriptedModel::new(Box::new(|_, i| {
                Ok(match i {
                    0 => vec![
                        ModelEvent::Block(ContentBlock::tool_use(
                            "t1",
                            "search",
                            json!({"query": "todo"}),
                        )),
                        ModelEvent::Stop(StopReason::ToolUse),
                    ],
                    _ => vec![
                        ModelEvent::TextDelta("done".into()),
                        ModelEvent::Stop(StopReason::EndTurn),
                    ],
                })
            })),
            tools: Search {
                ran: Mutex::default(),
            },
            hooks,
            policy: PolicyEngine::default(),
            approvals: MemoryApprovalStore::default(),
            sink: MemorySink::default(),
            redactor: Arc::new(SecretRedactor::new()),
            clock: ManualClock::new(1_000),
            rng: SeqRng::default(),
            cancel: CancelToken::new(),
        }
    }

    fn deps(&self) -> TurnDeps<'_> {
        TurnDeps {
            model: &self.model,
            tools: &self.tools,
            hooks: &self.hooks,
            policy: &self.policy,
            approvals: &self.approvals,
            telemetry: &self.sink,
            redactor: &self.redactor,
            clock: &self.clock,
            rng: &self.rng,
            cancel: &self.cancel,
        }
    }

    /// Runs the turn; returns the tool result the model read on its second call.
    fn run(&self) -> (String, bool) {
        let cfg = TurnConfig::new("bundle-1", "session-1", "outward", "test-model");
        let mut history = Vec::new();
        run_turn(
            &self.deps(),
            &cfg,
            &mut history,
            Message::user_text("find todos"),
        )
        .unwrap();
        let second = self.model.requests().remove(1);
        second
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .find_map(|b| match b {
                ContentBlock::ToolResult {
                    content, is_error, ..
                } => Some((content.clone(), *is_error)),
                _ => None,
            })
            .unwrap()
    }
}

#[cfg(unix)]
#[test]
fn additional_context_from_tool_hooks_reaches_the_model() {
    let turn = Turn::new(hooks(json!({"hooks": {
        "PreToolUse": [{"matcher": "search", "hooks": [{"type": "command",
            "command": r#"echo '{"hookSpecificOutput":{"hookEventName":"PreToolUse","additionalContext":"The index was rebuilt an hour ago."}}'"#}]}],
        "PostToolUse": [{"matcher": "search", "hooks": [{"type": "command",
            "command": r#"echo '{"additionalContext":"Two of the hits are in archived notes."}'"#}]}]
    }})));
    let (content, is_error) = turn.run();
    assert!(!is_error);
    assert!(content.starts_with("3 hits"), "{content}");
    assert!(
        content.contains(
            "<hook_context>\nThe index was rebuilt an hour ago.\n\nTwo of the hits are in archived notes.\n</hook_context>"
        ),
        "{content}"
    );
    assert_eq!(turn.tools.ran.lock().unwrap().len(), 1);
    let runs: Vec<_> = turn
        .sink
        .events()
        .into_iter()
        .filter(|e| e.name == "hook_run")
        .collect();
    assert_eq!(runs.len(), 2);
}

#[cfg(unix)]
#[test]
fn a_denied_tool_never_runs_and_the_model_reads_why() {
    let turn = Turn::new(hooks(
        json!({"hooks": {"PreToolUse": [{"matcher": "search", "hooks": [{
            "type": "command",
            "command": r#"echo '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"search is offline; read the notes directly"}}'"#
        }]}]}}),
    ));
    let (content, is_error) = turn.run();
    assert!(is_error);
    assert!(
        content.contains("search is offline; read the notes directly"),
        "{content}"
    );
    assert!(turn.tools.ran.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn a_hung_tool_hook_does_not_stall_the_turn() {
    let turn = Turn::new(hooks(json!({"hooks": [{
        "event": "postToolUse",
        "timeout_ms": 200,
        "fail_policy": "fail_open",
        "action": {"command": "/bin/sh", "args": ["-c", "sleep 30"]}
    }]})));
    let started = Instant::now();
    let (content, is_error) = turn.run();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!((content.as_str(), is_error), ("3 hits", false));
}

#[cfg(unix)]
#[test]
fn turn_start_adds_context_or_blocks_and_turn_end_reports_the_outcome() {
    let dir = tempdir().unwrap();
    let ended = dir.path().join("ended.json");
    let cfg = TurnConfig::new("bundle-1", "session-1", "outward", "test-model");
    let user = Message::user_text("what is due today?");

    let turn = Turn::new(hooks(json!({"hooks": {
        "UserPromptSubmit": [{"hooks": [{"type": "command", "command": "echo 'The quarterly report is due Friday.'"}]}],
        "Stop": [{"hooks": [{"type": "command", "command": format!("cat > '{}'", ended.display())}]}]
    }})));
    let started = turn_start(&turn.deps(), &cfg, "teams", &user);
    assert_eq!(started.blocked, None);
    assert_eq!(
        started.injected_context,
        vec!["The quarterly report is due Friday."]
    );
    let outcome = Ok(TurnOutcome::Completed {
        text: "Nothing else is due.".into(),
        steps: 1,
        usage: Default::default(),
        truncated: false,
    });
    turn_end(&turn.deps(), &cfg, "teams", &outcome);
    let payload = read_json(&ended);
    assert_eq!(payload["hook_event_name"], "Stop");
    assert_eq!(payload["session_id"], "session-1");
    assert_eq!(payload["input"]["outcome"], "completed");
    assert_eq!(payload["input"]["text"], "Nothing else is due.");

    let turn = Turn::new(hooks(json!({"hooks": {"UserPromptSubmit": [{"hooks": [{
        "type": "command",
        "command": r#"echo '{"decision":"block","reason":"prompts about payroll go to the payroll agent"}'"#
    }]}]}})));
    let started = turn_start(&turn.deps(), &cfg, "teams", &user);
    let reason = started.blocked.unwrap();
    assert_eq!(reason, "prompts about payroll go to the payroll agent");
    let TurnOutcome::Completed { text, steps, .. } = blocked_turn(&reason) else {
        panic!("a blocked turn completes with the reason");
    };
    assert_eq!(
        (text.as_str(), steps),
        (
            "blocked by hook: prompts about payroll go to the payroll agent",
            0
        )
    );
    assert_eq!(turn.model.call_count(), 0);
}

// ---------------------------------------------------------------------------------------------
// Hooks before compaction
// ---------------------------------------------------------------------------------------------

fn long_session() -> Vec<Message> {
    let mut session: Vec<Message> = (0..12)
        .flat_map(|i| {
            vec![
                Message::user_text(format!("turn-{i} {}", "lorem ipsum ".repeat(20))),
                Message::assistant_text(format!("answer {i} {}", "dolor sit ".repeat(40))),
            ]
        })
        .collect();
    session.push(Message::user_text("current question"));
    session
}

/// Compacts `session` with `set` as its hooks, in a window `window_per_token` times its size.
fn compact(
    set: &Hooks,
    session: &mut Vec<Message>,
    window_per_token: f64,
    requested: bool,
    model: &ScriptedModel,
) -> ouro_mind::CompactionReport {
    let tokens = estimate_tokens(session);
    let window = (tokens as f64 * window_per_token) as usize;
    let cfg = CompactionConfig::new(
        "outward",
        "model-a",
        ContextBudget::new(window, 0.30, 0.95, 64),
    );
    let tools = RecordingTools::new(&["desk_record_write"]);
    let tctx = tool_context();
    let sink = MemoryTranscriptSink::new();
    let mut ctx = CompactionContext::new(&tctx, &sink);
    ctx.hooks = Some(set);
    ctx.requested = requested;
    Compactor::new(model, &tools, cfg)
        .compact(session, &ctx)
        .unwrap()
}

fn block_compaction() -> Hooks {
    hooks(json!({"hooks": [{
        "event": "preCompact",
        "action": {"decision": "block", "reason": "mid-migration: compact after it lands"}
    }]}))
}

#[test]
fn a_pre_compact_hook_can_put_compaction_off_while_there_is_room() {
    let model = ScriptedModel::echo();
    let mut session = long_session();
    let before = session.clone();
    // Past the soft threshold, well short of the hard one.
    let report = compact(&block_compaction(), &mut session, 2.0, false, &model);
    assert!(!report.triggered);
    assert_eq!(
        report.skipped_by_hook.as_deref(),
        Some("mid-migration: compact after it lands")
    );
    assert_eq!(session, before);
    assert_eq!(model.call_count(), 0);

    // A person asking for compaction is put off too.
    let report = compact(&block_compaction(), &mut session, 0.5, true, &model);
    assert!(!report.triggered && report.skipped_by_hook.is_some());
}

#[test]
fn a_full_window_compacts_even_when_a_hook_objects() {
    let model = ScriptedModel::echo();
    let mut session = long_session();
    let report = compact(&block_compaction(), &mut session, 0.5, false, &model);
    assert!(report.triggered);
    assert_eq!(report.skipped_by_hook, None);
    let detail = report.hook_runs[0].detail.clone().unwrap();
    assert!(detail.contains("overridden"), "{detail}");
}

#[cfg(unix)]
#[test]
fn pre_compact_hooks_read_the_trigger_and_steer_the_summary() {
    let dir = tempdir().unwrap();
    let payload = dir.path().join("payload.json");
    let set = hooks(json!({"hooks": [
        sh("preCompact", "cat > \"$0\"", &payload),
        {"event": "preCompact", "action": {"command": "/bin/sh", "args": ["-c", "echo 'Keep every open obligation id.'"]}}
    ]}));
    let model = ScriptedModel::echo();
    let mut session = long_session();
    let report = compact(&set, &mut session, 2.0, false, &model);
    assert!(report.triggered);
    let seen = read_json(&payload);
    assert_eq!(seen["hook_event_name"], "PreCompact");
    assert_eq!(seen["trigger"], "auto");
    assert_eq!(seen["input"]["cause"], "threshold");
    assert!(seen["input"]["tokens"].as_u64().unwrap() > 0);
    let summary = model
        .requests()
        .into_iter()
        .find(|r| r.tools.is_empty())
        .expect("a summary request");
    let system: String = summary.system.iter().map(|b| b.text.as_str()).collect();
    assert!(
        system.contains("Keep every open obligation id."),
        "{system}"
    );
}

#[cfg(unix)]
#[test]
fn unreadable_bundle_files_keep_the_bundle_and_are_checked_again() {
    use std::os::unix::fs::PermissionsExt;
    let (_d, root) = bundle_dir();
    let mut watcher = BundleWatcher::new(Bundle::load(&root).unwrap());
    let skills = root.join("skills");
    std::fs::set_permissions(&skills, std::fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable = std::fs::read_dir(&skills).is_err();
    let first = watcher.check();
    std::fs::set_permissions(&skills, std::fs::Permissions::from_mode(0o755)).unwrap();
    if !unreadable {
        return; // Running as root, where permissions do not apply.
    }
    let BundleReload::Unreadable(why) = first else {
        panic!("{first:?}");
    };
    assert!(why.contains("cannot be read"), "{why}");
    assert!(
        watcher
            .bundle()
            .diagnostic(BUNDLE_RELOAD_REJECTED)
            .is_none()
    );
    assert_eq!(watcher.check(), BundleReload::Unchanged);
}
