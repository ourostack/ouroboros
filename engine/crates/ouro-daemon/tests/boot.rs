#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_core::policy::ApprovalAnswer;
use ouro_core::{
    CancelToken, Effect, ModelError, ModelExecutor, ModelRequest, ModelStream, ToolCall,
    ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_daemon::{Daemon, DaemonError, SyntheticModel, TurnRequest, provider_settings};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn agent(extra: Value) -> Value {
    let mut base = json!({
        "name": "synthetic",
        "humanFacing": {"provider": "synthetic", "model": "synthetic-1"},
        "agentFacing": {"provider": "synthetic", "model": "synthetic-1"},
        "senses": {"cli": {"enabled": true}},
    });
    for (k, v) in extra.as_object().unwrap() {
        base[k] = v.clone();
    }
    base
}

fn synthetic_bundle(dir: &Path, agent_json: &Value) -> PathBuf {
    let root = dir.join("synthetic.ouro");
    write(&root, "agent.json", &agent_json.to_string());
    write(&root, "psyche/SOUL.md", "I keep promises.");
    write(
        &root,
        "arc/obligations/obl-1.json",
        &json!({"id": "obl-1", "status": "pending", "title": "Reply to a synthetic friend"})
            .to_string(),
    );
    write(
        &root,
        "arc/cares/care-1.json",
        &json!({"id": "care-1", "title": "Synthetic care", "status": "active"}).to_string(),
    );
    root
}

struct CountingModel(AtomicUsize);

impl ModelExecutor for CountingModel {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        SyntheticModel.complete(r, c)
    }
}

struct Danger(Arc<AtomicUsize>);

impl ToolExecutor for Danger {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("wire_money", "Send money.", json!({"type": "object"}))
                .with_effect(Effect::Consequential, true),
        ]
    }

    fn execute(&self, _: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        assert!(ctx.approved, "consequential tool ran without approval");
        self.0.fetch_add(1, Ordering::SeqCst);
        ToolOutcome::ok("sent")
    }
}

#[test]
fn boots_inspects_and_reports_status_without_creating_state() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let d = Daemon::open(&root).unwrap();

    let inspect = d.inspect();
    assert_eq!(inspect["agent"], "synthetic");
    assert_eq!(inspect["lanes"]["outward"]["complete"], true);
    assert_eq!(inspect["senses"], json!(["cli"]));

    let status = d.status().unwrap();
    assert_eq!(status["ready"], true);
    assert_eq!(status["state"]["db_present"], false);
    assert!(!root.join("state").exists());
    assert_eq!(d.doctor()["ok"], true);
}

#[test]
fn migrate_arc_imports_the_v1_layout_into_wal_sqlite_and_status_counts_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let d = Daemon::open(&root).unwrap();

    let receipt = d.migrate_arc().unwrap();
    assert_eq!(receipt.counts["obligations"], 1);
    assert_eq!(receipt.counts["cares"], 1);
    let again = d.migrate_arc().unwrap();
    assert!(
        again.inserted.values().all(|n| *n == 0),
        "import is idempotent"
    );

    let status = d.status().unwrap();
    assert_eq!(status["state"]["db_present"], true);
    assert_eq!(status["state"]["records"]["obligations"], 1);
    assert_eq!(status["state"]["records"]["cares"], 1);
}

#[test]
fn a_turn_runs_end_to_end_and_the_session_continues_across_runs() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let d = Daemon::open(&root).unwrap();
    d.migrate_arc().unwrap();

    let first = d
        .run_turn(&TurnRequest::new("s1", "hello there"), &SyntheticModel)
        .unwrap();
    assert_eq!(first.status, "completed");
    assert_eq!(first.text, "synthetic reply: hello there");
    assert!(first.events.contains(&"turn_end".to_string()));

    let model = CountingModel(AtomicUsize::new(0));
    let mut again = TurnRequest::new("s1", "and again");
    again.inbound_key = Some("cli:test:2".into());
    let second = d.run_turn(&again, &model).unwrap();
    assert_eq!(second.text, "synthetic reply: and again");

    let stored: Vec<Value> = serde_json::from_str(
        &std::fs::read_to_string(root.join("state/sessions/s1.history.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(stored.len(), 4, "two user and two assistant messages");

    let replay = d.run_turn(&again, &model).unwrap();
    assert_eq!(replay.status, "duplicate");
    assert_eq!(
        model.0.load(Ordering::SeqCst),
        1,
        "a replayed key never calls the model"
    );
}

#[test]
fn a_tool_turn_writes_the_desk_record_through_the_loop() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let d = Daemon::open(&root).unwrap();

    let r = d
        .run_turn(
            &TurnRequest::new(
                "s2",
                r#"/tool desk_record_write {"text":"remember the milk"}"#,
            ),
            &SyntheticModel,
        )
        .unwrap();
    assert_eq!(r.status, "completed");
    assert_eq!(r.steps, 2);
    assert!(r.text.starts_with("synthetic: tool result: appended to"));
    let diary: Vec<_> = std::fs::read_dir(root.join("desk/_record/diary"))
        .unwrap()
        .collect();
    assert_eq!(diary.len(), 1);
    let text = std::fs::read_to_string(diary[0].as_ref().unwrap().path()).unwrap();
    assert!(text.contains("remember the milk"));
}

#[test]
fn a_consequential_tool_waits_for_a_digest_bound_approval_then_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let ran = Arc::new(AtomicUsize::new(0));
    let d = Daemon::open(&root)
        .unwrap()
        .with_tools(Box::new(Danger(ran.clone())));
    let req = TurnRequest::new("s3", r#"/tool wire_money {"amount":5}"#);

    let waiting = d.run_turn(&req, &SyntheticModel).unwrap();
    assert_eq!(waiting.status, "awaiting_approval");
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    let approval = waiting.approval.unwrap();

    let wrong = ApprovalAnswer {
        checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
        digest: "0".repeat(64),
        approved: true,
        actor_trust: Trust::Family,
    };
    assert!(d.resume(&req, &wrong, &SyntheticModel).is_err());
    assert_eq!(
        ran.load(Ordering::SeqCst),
        0,
        "a tampered digest runs nothing"
    );

    let right = ApprovalAnswer {
        digest: approval["digest"].as_str().unwrap().into(),
        ..wrong
    };
    let done = d.resume(&req, &right, &SyntheticModel).unwrap();
    assert_eq!(done.status, "completed");
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    assert!(
        d.resume(&req, &right, &SyntheticModel).is_err(),
        "single use"
    );
}

#[test]
fn long_sessions_compact_with_the_flush_and_never_lose_history() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(
        dir.path(),
        &agent(json!({"context": {"max_tokens": 6000, "compaction_reserve_tokens": 500}})),
    );
    let d = Daemon::open(&root).unwrap();
    let filler = "x".repeat(2400);
    let mut compacted = false;
    for i in 0..12 {
        let mut req = TurnRequest::new("long", &format!("turn {i} {filler}"));
        req.inbound_key = Some(format!("cli:long:{i}"));
        let r = d.run_turn(&req, &SyntheticModel).unwrap();
        compacted |= r.compacted;
    }
    assert!(
        compacted,
        "the soft threshold should have triggered compaction"
    );
    let stored: Vec<Value> = serde_json::from_str(
        &std::fs::read_to_string(root.join("state/sessions/long.history.json")).unwrap(),
    )
    .unwrap();
    assert!(!stored.is_empty());
    assert!(
        stored
            .iter()
            .any(|m| m.to_string().contains("compaction_summary"))
    );
}

#[test]
fn an_incomplete_lane_or_a_blocking_diagnostic_refuses_before_any_model_call() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(
        dir.path(),
        &agent(json!({"agentFacing": {"provider": "synthetic"}})),
    );
    let d = Daemon::open(&root).unwrap();
    let mut req = TurnRequest::new("s", "hi");
    req.lane = ouro_mind::LaneName::Inner;
    let err = d.run_turn(&req, &SyntheticModel).unwrap_err();
    assert_eq!(err.code(), "bundle_not_ready");
    let DaemonError::BundleNotReady(found) = err else {
        panic!("expected diagnostics");
    };
    assert!(
        found.iter().any(|d| d.code == "provider_model_missing"),
        "{found:?}"
    );

    let other = tempfile::tempdir().unwrap();
    let secret = format!("sk-{}", "a".repeat(30));
    let root = synthetic_bundle(
        other.path(),
        &agent(json!({"integrations": {"openai": {"apiKey": secret}}})),
    );
    let d = Daemon::open(&root).unwrap();
    let err = d
        .run_turn(&TurnRequest::new("s", "hi"), &SyntheticModel)
        .unwrap_err();
    assert!(matches!(err, DaemonError::BundleNotReady(_)));
    assert!(!err.to_string().contains(&secret));
    assert_eq!(d.doctor()["ok"], false);
}

#[test]
fn provider_names_map_to_adapters_and_unknown_names_are_refused() {
    for name in [
        "anthropic",
        "openai",
        "openai-codex",
        "minimax",
        "github-copilot",
    ] {
        assert!(provider_settings(name, "test-credential").is_ok(), "{name}");
    }
    let err = provider_settings("nope", "x").unwrap_err();
    assert_eq!(err.code(), "provider_unsupported");
}

#[test]
fn hooks_json_in_the_bundle_blocks_a_tool_before_it_runs() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    write(
        &root,
        "hooks.json",
        &json!({"hooks": [{"event": "preToolUse", "matcher": "desk_record_write",
            "action": {"decision": "block", "reason": "desk is frozen"}}]})
        .to_string(),
    );
    let d = Daemon::open(&root).unwrap();
    let r = d
        .run_turn(
            &TurnRequest::new("h", r#"/tool desk_record_write {"text":"nope"}"#),
            &SyntheticModel,
        )
        .unwrap();
    assert!(
        r.text.contains("desk is frozen") || r.text.contains("blocked"),
        "{}",
        r.text
    );
    assert!(!root.join("desk/_record/diary").exists());
}
