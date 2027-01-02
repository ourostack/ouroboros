//! What the agent's work costs: by job, account and model, never zero for a price nobody knows,
//! and told when a job suddenly costs far more than it usually does.

use ouro_arc::parse_iso8601_utc_ms;
use ouro_core::policy::ApprovalAnswer;
use ouro_core::{
    CancelToken, Clock, ContentBlock, Effect, ManualClock, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, StopReason, ToolCall, ToolContext, ToolDescriptor, ToolExecutor,
    ToolOutcome, Trust, Usage,
};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest, run_habit_now_on_daemon};
use ouro_sense_host::identity::{GroupChat, Participant};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const MINUTE: u64 = 60_000;
const DAY: u64 = 24 * 60 * MINUTE;

/// Answers as the synthetic model does, as a call to `model` on `account`.
struct Metered {
    account: &'static str,
    model: &'static str,
    usage: Option<Usage>,
    told: Mutex<Vec<String>>,
}

impl Metered {
    fn new(account: &'static str, model: &'static str, usage: Option<Usage>) -> Arc<Self> {
        Arc::new(Self {
            account,
            model,
            usage,
            told: Mutex::default(),
        })
    }

    /// The cost lines its newest request holds.
    fn told(&self) -> Vec<String> {
        let told = self.told.lock().unwrap();
        let lines = told.last().unwrap().lines();
        lines
            .filter(|line| line.starts_with("cost jump"))
            .map(str::to_owned)
            .collect()
    }
}

impl ModelExecutor for Metered {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let last = request.messages.last().unwrap();
        self.told.lock().unwrap().push(last.text());
        let call = cancel.dispatch_model(self.model, None, Some(self.account));
        let said = SyntheticModel.complete(request, cancel)?;
        let used = self.usage.map(|usage| Ok(ModelEvent::Usage(usage)));
        let said = said.filter(|event| !matches!(event, Ok(ModelEvent::Usage(_))));
        Ok(call.stream(Box::new(used.into_iter().chain(said))))
    }
}

/// Keeps finding one more thing to check, for `calls` calls of `minutes` each, every one reading
/// more than the one before. A request that doesn't say `BUSY` gets the synthetic model's answer.
struct Busy {
    clock: Arc<ManualClock>,
    minutes: u64,
    calls: u64,
    /// For each call, the minutes since the first and the cost lines its request holds.
    heard: Mutex<Vec<(u64, Vec<String>)>>,
}

const BUSY: &str = "Keep checking";

impl Busy {
    fn new(w: &World, minutes: u64, calls: u64) -> Arc<Self> {
        Arc::new(Self {
            clock: w.clock.clone(),
            minutes,
            calls,
            heard: Mutex::default(),
        })
    }

    /// The cost lines of the whole turn, each with the minute it came. The turn made all its calls.
    fn told(&self) -> Vec<(u64, String)> {
        let heard = self.heard.lock().unwrap();
        assert_eq!(heard.len() as u64, self.calls, "the turn was cut short");
        let lines = &heard.last().unwrap().1;
        let came = |n: usize| heard.iter().find(|(_, held)| held.len() > n).unwrap().0;
        let each = lines.iter().enumerate();
        each.map(|(n, line)| (came(n), line.clone())).collect()
    }
}

impl ModelExecutor for Busy {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let texts: Vec<String> = (request.messages.iter())
            .flat_map(|m| m.content.iter())
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        if !texts
            .iter()
            .any(|text| text.contains(BUSY) && !text.starts_with("/tool"))
        {
            return SyntheticModel.complete(request, cancel);
        }
        let cost = texts
            .into_iter()
            .filter(|text| text.starts_with("[harness: now] cost"));
        let mut heard = self.heard.lock().unwrap();
        let n = heard.len() as u64;
        heard.push((n * self.minutes, cost.collect()));
        let call = cancel.dispatch_model("claude-opus-5-6", None, Some("anthropic"));
        self.clock.advance(self.minutes * MINUTE);
        let (said, stop) = if n + 1 < self.calls {
            let look = ContentBlock::tool_use(format!("look-{n}"), "look", json!({"at": n}));
            (ModelEvent::Block(look), StopReason::ToolUse)
        } else {
            (
                ModelEvent::TextDelta("All checked.".into()),
                StopReason::EndTurn,
            )
        };
        let usage = ModelEvent::Usage(used(50_000 + n * 10_000, 1_000).unwrap());
        let events = [said, usage, ModelEvent::Stop(stop)];
        Ok(call.stream(Box::new(events.into_iter().map(Ok))))
    }
}

/// A tool its person must approve, and one that only looks.
struct OwnTools;

impl ToolExecutor for OwnTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let tool = |name, what| ToolDescriptor::new(name, what, json!({"type": "object"}));
        vec![
            tool("send_money", "Send money.").with_effect(Effect::Consequential, true),
            tool("look", "Look at one more thing.").with_effect(Effect::Read, false),
        ]
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        ToolOutcome::ok(format!("done: {}", call.input))
    }
}

struct World {
    _dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    daemon: Daemon,
}

fn world() -> World {
    world_named("spender")
}

fn world_named(name: &str) -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(format!("{name}.ouro"));
    for dir in ["psyche", "habits"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": name, "outward": lane, "inner": lane});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "I keep promises.").unwrap();
    let habit =
        "---\ntitle: Tidy\ncadence: 1d\nstatus: active\n---\nTidy the notes. Keep checking.\n";
    std::fs::write(root.join("habits/tidy.md"), habit).unwrap();
    let start = parse_iso8601_utc_ms("2026-12-10T02:31:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(start));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let daemon = daemon.with_extra_tools(Arc::new(OwnTools));
    World {
        _dir: dir,
        clock,
        daemon,
    }
}

impl World {
    fn chat(&self, session: &str, trust: Trust, text: &str, model: &Metered) {
        let mut turn = TurnRequest::new(session, text);
        turn.trust = trust;
        // Two turns at one moment would be the same turn.
        self.clock.advance(10);
        self.daemon.run_turn(&turn, model).unwrap();
    }

    fn tidy(&self, model: &Arc<Metered>) {
        let model = Arc::clone(model) as Arc<dyn ModelExecutor>;
        run_habit_now_on_daemon(&self.daemon, model, "tidy").unwrap();
    }

    fn costs(&self) -> Value {
        // A call of its own, on a model whose cost no test looks at.
        let asks = Metered::new("minimax", "MiniMax-M3", None);
        self.chat("asks", Trust::Family, "/tool costs {}", &asks);
        serde_json::from_str(&self.answer("asks")).unwrap()
    }

    fn query(&self, sql: &str) -> Value {
        let reader = Metered::new("fictional-reader", "reader", None);
        self.chat(
            "reader",
            Trust::Family,
            &format!("/tool arc_query {}", json!({"sql": sql})),
            &reader,
        );
        serde_json::from_str(&self.answer("reader")).unwrap()
    }

    /// What the newest tool call in `session` answered.
    fn answer(&self, session: &str) -> String {
        self.answer_for(session, None)
    }

    fn answer_for(&self, session: &str, call_id: Option<&str>) -> String {
        let arc = self.daemon.arc_store().unwrap();
        let saved = arc.session_history_blob(session).unwrap().unwrap();
        let history: Vec<Value> = serde_json::from_str(&saved).unwrap();
        let blocks = history.iter().rev().filter_map(|m| m["content"].as_array());
        let answer = blocks.flatten().find(|b| {
            b["type"] == "tool_result" && call_id.is_none_or(|id| b["tool_use_id"] == id)
        });
        ouro_core::outside::unmarked(answer.unwrap()["content"].as_str().unwrap()).to_owned()
    }
}

fn row<'a>(period: &'a Value, by: &str, name: &str) -> &'a Value {
    let rows = period[format!("by_{by}")].as_array().unwrap();
    rows.iter()
        .find(|row| row[by] == name)
        .unwrap_or_else(|| panic!("no {by} {name} in {period}"))
}

fn used(input: u64, output: u64) -> Option<Usage> {
    Some(Usage {
        input_tokens: input,
        output_tokens: output,
        ..Usage::default()
    })
}

struct WakeRequests {
    usage: Option<Usage>,
    reject_first: bool,
    skip: bool,
    tool: Option<ToolCall>,
    fail_after_tool: bool,
}

impl ModelExecutor for WakeRequests {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if self.skip {
            cancel.skip_model_call();
            return Ok(Box::new(
                [
                    Ok(ModelEvent::TextDelta("NO_REPLY".into())),
                    Ok(ModelEvent::Stop(ouro_core::StopReason::EndTurn)),
                ]
                .into_iter(),
            ));
        }
        let after_tool = request.messages.last().is_some_and(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ouro_core::ContentBlock::ToolResult { .. }))
        });
        if let Some(tool) = self.tool.as_ref().filter(|_| !after_tool) {
            let declared = request.tools.iter().find(|d| d.name == tool.name);
            assert!(
                declared.is_some(),
                "the real tool was not offered: {}",
                tool.name
            );
            assert_eq!(
                declared.unwrap().effect == Effect::Read,
                tool.name == "read_file"
            );
        }
        if self.reject_first {
            let rejected = cancel.dispatch_model("tried", Some("requested"), Some("fictional"));
            drop(rejected);
        }
        let call = cancel.dispatch_model("tried", Some("requested"), Some("fictional"));
        if after_tool && self.fail_after_tool {
            return Err(ModelError::Invalid("fictional request interrupted".into()));
        }
        call.report()
            .response(Some("fictional-response"), Some("answered"), None);
        let mut events: Vec<_> = self.usage.map(ModelEvent::Usage).into_iter().collect();
        if let Some(tool) = self.tool.as_ref().filter(|_| !after_tool) {
            events.push(ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                &tool.id,
                &tool.name,
                tool.input.clone(),
            )));
            events.push(ModelEvent::Stop(ouro_core::StopReason::ToolUse));
        } else {
            events.push(ModelEvent::TextDelta("NO_REPLY".into()));
            events.push(ModelEvent::Stop(ouro_core::StopReason::EndTurn));
        }
        Ok(call.stream(Box::new(events.into_iter().map(Ok))))
    }
}

#[test]
fn no_op_tool_invocations_leave_a_monitor_rested_after_reopening() {
    for name in ["open_folder", "job_kill", "resolve_friction"] {
        let w = world_named("fictional-fern");
        let input = if name == "job_kill" {
            let seed = Metered::new("fictional", "fictional", None);
            w.chat(
                "cli",
                Trust::Family,
                &format!(
                    "/tool shell {}",
                    json!({"command": "echo fictional", "background": true})
                ),
                &seed,
            );
            let started: Value = serde_json::from_str(&w.answer("cli")).unwrap();
            let job = started["job_id"].as_str().unwrap();
            crate::patience::until("the fictional job has already exited", || {
                w.chat(
                    "status",
                    Trust::Family,
                    &format!("/tool job_status {}", json!({"job_id": job})),
                    &seed,
                );
                let status: Value = serde_json::from_str(&w.answer("status")).unwrap();
                status["status"] == "exited"
            });
            json!({"job_id": job})
        } else if name == "resolve_friction" {
            json!({
                "fingerprints": ["nonexistent"],
                "status": "resolved",
                "resolution": "fictional no-op"
            })
        } else {
            json!({})
        };
        let mut wake = TurnRequest::new("scheduled:fictional-monitor", "Inspect the stand-in.");
        wake.trust = Trust::Family;
        wake.inbound_key = Some("no-op-wake".into());
        let model = WakeRequests {
            usage: used(8, 2),
            reject_first: false,
            skip: false,
            tool: Some(ToolCall {
                id: "stand-in-effect".into(),
                name: name.into(),
                input,
            }),
            fail_after_tool: false,
        };
        w.daemon.run_turn(&wake, &model).unwrap();
        if name == "resolve_friction" {
            let answer = w.answer_for("scheduled:fictional-monitor", Some("stand-in-effect"));
            let result: Value =
                serde_json::from_str(&answer).unwrap_or_else(|e| panic!("{e}: {answer}"));
            assert_eq!(result["closed"], json!([]));
            assert_eq!(result["missing"], json!(["nonexistent"]));
        }
        let sql = "SELECT outcome FROM turn_attempts WHERE inbound_key='no-op-wake'";
        assert_eq!(w.query(sql)["rows"][0]["outcome"], "rested", "{name}");
        let root = w.daemon.bundle().root().to_path_buf();
        drop(w.daemon);
        let w = World {
            daemon: Daemon::open(&root).unwrap().with_clock(w.clock.clone()),
            ..w
        };
        assert_eq!(w.query(sql)["rows"][0]["outcome"], "rested", "{name}");
    }
}

#[test]
fn a_friction_effect_before_a_later_write_failure_keeps_the_monitor_acted() {
    let w = world_named("fictional-fern");
    let dir = w.daemon.bundle().root().join("desk").join("_friction");
    std::fs::create_dir_all(&dir).unwrap();
    // NTFS's 255-character component limit permits the record, but not its longer temporary name.
    let long_fingerprint = "x".repeat(240);
    for fingerprint in ["first", long_fingerprint.as_str()] {
        let record = json!({
            "fingerprint": fingerprint,
            "component": "fixture",
            "severity": "low",
            "symptom": "fictional problem",
            "status": "open",
            "occurrences": 1,
            "first_seen_ms": 1,
            "last_seen_ms": 1
        });
        std::fs::write(dir.join(format!("{fingerprint}.json")), record.to_string()).unwrap();
    }
    let mut wake = TurnRequest::new("scheduled:fictional-monitor", "Close the stand-ins.");
    wake.trust = Trust::Family;
    wake.inbound_key = Some("partial-friction-wake".into());
    let model = WakeRequests {
        usage: used(8, 2),
        reject_first: false,
        skip: false,
        tool: Some(ToolCall {
            id: "stand-in-effect".into(),
            name: "resolve_friction".into(),
            input: json!({
                "fingerprints": ["first", long_fingerprint],
                "status": "resolved",
                "resolution": "fictional fix"
            }),
        }),
        fail_after_tool: false,
    };
    w.daemon.run_turn(&wake, &model).unwrap();
    assert!(
        w.answer_for("scheduled:fictional-monitor", Some("stand-in-effect"))
            .contains("failed writing friction entry"),
        "{}",
        w.answer_for("scheduled:fictional-monitor", Some("stand-in-effect"))
    );
    let first: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("first.json")).unwrap()).unwrap();
    assert_eq!(first["status"], "resolved");
    let second: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join(format!("{long_fingerprint}.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(second["status"], "open");
    let sql = "SELECT outcome FROM turn_attempts WHERE inbound_key='partial-friction-wake'";
    assert_eq!(w.query(sql)["rows"][0]["outcome"], "acted");
}

#[test]
fn friction_checks_and_redundant_accepts_are_rested_but_a_new_acceptance_is_acted() {
    for (action, owner, changed) in [
        ("check", None, false),
        ("check", Some("fictional-other"), false),
        ("accept", Some("fictional-family"), false),
        ("accept", Some("fictional-other"), false),
        ("accept", None, true),
    ] {
        let w = world_named("fictional-fern");
        w.daemon
            .arc_store()
            .unwrap()
            .set_machine("fictional-machine")
            .unwrap();
        let dir = w.daemon.bundle().root().join("desk").join("_friction");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fp1.json");
        let record = json!({
            "fingerprint": "fp1",
            "component": "fixture",
            "severity": "low",
            "symptom": "fictional problem",
            "status": "open",
            "occurrences": 1,
            "first_seen_ms": 1,
            "last_seen_ms": 1,
            "offer": {
                "id": "deadbeefdeadbeef",
                "title": "Fictional offer",
                "machine": "fictional-machine",
                "accepted_by": owner,
                "accepted_ms": owner.map(|_| 1)
            }
        });
        let before = record.to_string();
        std::fs::write(&path, &before).unwrap();
        let mut root = TurnRequest::new("fictional-family", "Inspect the stand-in offer.");
        root.trust = Trust::Family;
        root.inbound_key = Some("friction-offer-root".into());
        let model = WakeRequests {
            usage: used(8, 2),
            reject_first: false,
            skip: false,
            tool: Some(ToolCall {
                id: "stand-in-effect".into(),
                name: "report_friction".into(),
                input: json!({action: "deadbeefdeadbeef"}),
            }),
            fail_after_tool: false,
        };
        w.daemon.run_turn(&root, &model).unwrap();
        let answer = w.answer_for("fictional-family", Some("stand-in-effect"));
        let result: Value =
            serde_json::from_str(&answer).unwrap_or_else(|e| panic!("{e}: {answer}"));
        assert_eq!(result["occurrences"], 1);
        let after = std::fs::read_to_string(&path).unwrap();
        if changed {
            let saved: Value = serde_json::from_str(&after).unwrap();
            assert_eq!(saved["offer"]["accepted_by"], "fictional-family");
            assert_ne!(after, before);
        } else {
            assert_eq!(after, before);
        }
        let outcome =
            w.query("SELECT outcome FROM turn_attempts WHERE inbound_key='friction-offer-root'");
        assert_eq!(
            outcome["rows"][0]["outcome"],
            if changed { "acted" } else { "rested" },
            "{action} with owner {owner:?}"
        );
        println!("Fictional friction {action}, changed={changed}: {outcome}");
    }
}

#[test]
fn a_shell_effect_before_a_nonzero_exit_keeps_the_monitor_acted() {
    let w = world_named("fictional-fern");
    let path = w.daemon.bundle().root().join("fictional-effect.txt");
    let command = if cfg!(windows) {
        format!("echo fictional > \"{}\" & exit /b 1", path.display())
    } else {
        format!("printf fictional > '{}'; exit 1", path.display())
    };
    let mut wake = TurnRequest::new("scheduled:fictional-monitor", "Inspect the stand-in.");
    wake.trust = Trust::Family;
    wake.inbound_key = Some("partial-effect-wake".into());
    let model = WakeRequests {
        usage: used(8, 2),
        reject_first: false,
        skip: false,
        tool: Some(ToolCall {
            id: "stand-in-effect".into(),
            name: "shell".into(),
            input: json!({"command": command}),
        }),
        fail_after_tool: false,
    };
    w.daemon.run_turn(&wake, &model).unwrap();
    assert!(std::fs::read_to_string(path).unwrap().contains("fictional"));
    let sql = "SELECT outcome FROM turn_attempts WHERE inbound_key='partial-effect-wake'";
    assert_eq!(w.query(sql)["rows"][0]["outcome"], "acted");
    let root = w.daemon.bundle().root().to_path_buf();
    drop(w.daemon);
    let w = World {
        daemon: Daemon::open(&root).unwrap().with_clock(w.clock.clone()),
        ..w
    };
    assert_eq!(w.query(sql)["rows"][0]["outcome"], "acted");
}

#[test]
fn a_partial_provider_usage_report_keeps_each_missing_count_unknown() {
    use ouro_providers::{FakeResponse, FakeTransport, OpenAiResponsesProvider, ResponsesConfig};

    for complete in [false, true] {
        let w = world_named("fictional-fern");
        let transport = Arc::new(FakeTransport::new());
        let usage = if complete {
            json!({
                "input_tokens": 9, "output_tokens": 0,
                "input_tokens_details": {"cached_tokens": 0}
            })
        } else {
            json!({"input_tokens": 9})
        };
        transport.push(FakeResponse::sse(&format!(
            "data: {}\n\ndata: {}\n\n",
            json!({"type": "response.output_text.delta", "delta": "NO_REPLY"}),
            json!({
                "type": "response.completed",
                "response": {
                    "id": "fictional-response", "model": "fictional-answer",
                    "output": [], "usage": usage
                }
            }),
        )));
        let model =
            OpenAiResponsesProvider::new(ResponsesConfig::openai("fictional-key"), transport);
        let mut wake = TurnRequest::new("scheduled:fictional-monitor", "Inspect the stand-in.");
        wake.trust = Trust::Family;
        wake.inbound_key = Some("partial-usage-wake".into());
        w.daemon.run_turn(&wake, &model).unwrap();
        let answer = w.query(
            "SELECT input_tokens,cached_tokens,output_tokens FROM model_calls \
             WHERE turn_id='partial-usage-wake'",
        );
        let rows = answer["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{answer}");
        if complete {
            assert_eq!(rows[0]["input_tokens"], 9);
            assert_eq!(rows[0]["cached_tokens"], 0);
            assert_eq!(rows[0]["output_tokens"], 0);
        } else {
            assert!(rows[0]["cached_tokens"].is_null(), "{answer}");
            assert!(rows[0]["output_tokens"].is_null(), "{answer}");
            assert!(rows[0]["input_tokens"].is_null(), "{answer}");
        }
        let total = w
            .query("SELECT total_input_tokens FROM model_calls WHERE turn_id='partial-usage-wake'");
        assert_eq!(total["rows"][0]["total_input_tokens"], 9, "{total}");
    }
}

#[test]
fn a_monitor_window_lists_each_request_on_two_isolated_agents() {
    for name in ["fictional-fern", "fictional-moss"] {
        let w = world_named(name);
        let start = w.clock.now_ms();
        for (key, usage, reject_first) in [
            ("wake-no-call", None, false),
            (
                "wake-metered",
                Some(Usage {
                    input_tokens: 8,
                    cache_read_tokens: 4,
                    output_tokens: 2,
                    ..Usage::default()
                }),
                true,
            ),
            ("wake-unknown", None, false),
            ("wake-zero", Some(Usage::default()), false),
        ] {
            w.clock.advance(10);
            let mut turn = TurnRequest::new("scheduled:fictional-monitor", "Look at the stand-in.");
            turn.inbound_key = Some(key.into());
            turn.trust = Trust::Family;
            turn.transport = Some("scheduler".into());
            let model = WakeRequests {
                usage,
                reject_first,
                skip: key == "wake-no-call",
                tool: None,
                fail_after_tool: false,
            };
            assert_eq!(
                w.daemon.run_turn(&turn, &model).unwrap().status,
                "completed"
            );
            assert_eq!(
                w.daemon.run_turn(&turn, &model).unwrap().status,
                "duplicate"
            );
        }
        let end = w.clock.now_ms();
        let sql = format!(
            "SELECT c.id AS call_id, i.idempotency_key AS turn_id, \
             substr(json_extract(i.payload, '$.session'), 11) AS habit_id, \
             c.requested_model, c.model, c.actual_model, c.account, \
             c.input_tokens, c.cached_tokens AS cached_input_tokens, c.output_tokens, t.outcome, \
             c.started_ms, c.ended_ms FROM inbound_journal i \
             JOIN turn_attempts t ON t.inbound_key = i.idempotency_key \
             LEFT JOIN model_calls c ON c.turn_id = i.idempotency_key \
             WHERE json_extract(i.payload, '$.session') = 'scheduled:fictional-monitor' \
             AND i.received_at_ms >= {start} AND i.received_at_ms <= {end} \
             ORDER BY i.received_at_ms, c.started_ms, c.id"
        );
        let reader = Metered::new("fictional-reader", "reader", None);
        w.chat(
            "reader",
            Trust::Family,
            &format!("/tool arc_query {}", json!({"sql": sql})),
            &reader,
        );
        let answer = w.answer("reader");
        let result: Value = serde_json::from_str(&answer)
            .unwrap_or_else(|_| panic!("the monitor-window query failed for {name}: {answer}"));
        let rows = result["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 5, "{result}");
        assert!(
            rows.iter()
                .any(|r| r["turn_id"] == "wake-no-call" && r["call_id"].is_null())
        );
        let metered: Vec<_> = rows
            .iter()
            .filter(|r| r["turn_id"] == "wake-metered")
            .collect();
        assert_eq!(metered.len(), 2);
        assert!(metered.iter().any(|r| r["input_tokens"] == 8
            && r["cached_input_tokens"] == 4
            && r["output_tokens"] == 2));
        assert!(metered.iter().any(|r| r["input_tokens"].is_null()));
        assert!(
            rows.iter()
                .filter(|r| !r["call_id"].is_null())
                .all(|r| r["requested_model"] == "requested"
                    && r["model"] == "tried"
                    && r["outcome"] == "rested")
        );
        assert!(
            rows.iter()
                .all(|r| r["habit_id"] == "fictional-monitor" && r["outcome"] == "rested")
        );
        assert!(rows.iter().any(|r| r["actual_model"] == "answered"));
        assert!(
            rows.iter()
                .any(|r| r["turn_id"] == "wake-unknown" && r["input_tokens"].is_null())
        );
        assert!(
            rows.iter()
                .any(|r| r["turn_id"] == "wake-zero" && r["input_tokens"] == 0)
        );
    }
}

#[test]
fn a_write_before_no_reply_stays_acted_after_a_restart_or_failed_request() {
    for (key, path, fail_after_tool, outcome) in [
        ("writes", "stand-in.txt", false, "acted"),
        ("failed-write", "psyche", false, "rested"),
        ("reads", "psyche/SOUL.md", false, "rested"),
        ("writes-then-fails", "stand-in.txt", true, "acted"),
    ] {
        let w = world_named("fictional-fern");
        let mut turn = TurnRequest::new("cli", "Look at the stand-in.");
        turn.inbound_key = Some(key.into());
        turn.trust = Trust::Family;
        let name = if key == "reads" {
            "read_file"
        } else {
            "write_file"
        };
        let model = WakeRequests {
            usage: used(8, 2),
            reject_first: false,
            skip: false,
            tool: Some(ToolCall {
                id: "stand-in-effect".into(),
                name: name.into(),
                input: json!({"path":w.daemon.bundle().root().join(path),"content":"fictional note"}),
            }),
            fail_after_tool,
        };
        let result = w.daemon.run_turn(&turn, &model);
        assert_eq!(result.is_err(), fail_after_tool, "{result:?}");
        let saved = w
            .daemon
            .arc_store()
            .unwrap()
            .session_history_blob(&turn.session)
            .unwrap()
            .unwrap();
        let history: Vec<Value> = serde_json::from_str(&saved).unwrap();
        let tool = history
            .iter()
            .rev()
            .flat_map(|m| m["content"].as_array().unwrap())
            .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == "stand-in-effect")
            .unwrap();
        assert_eq!(
            tool["is_error"].as_bool().unwrap_or(false),
            key == "failed-write",
            "{tool}"
        );
        let root = w.daemon.bundle().root().to_path_buf();
        drop(w.daemon);
        let daemon = Daemon::open(&root).unwrap().with_clock(w.clock.clone());
        let sql = format!(
            "SELECT c.id, c.turn_id, t.outcome FROM model_calls c \
             JOIN turn_attempts t ON t.inbound_key = c.turn_id WHERE c.turn_id = '{key}'"
        );
        let reader = Metered::new("fictional-reader", "reader", None);
        let mut query =
            TurnRequest::new("reader", &format!("/tool arc_query {}", json!({"sql":sql})));
        query.trust = Trust::Family;
        daemon.run_turn(&query, &*reader).unwrap();
        let w = World { daemon, ..w };
        let answer: Value = serde_json::from_str(&w.answer("reader")).unwrap();
        let rows = answer["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{answer}");
        assert!(
            rows.iter().all(|r| r["outcome"] == outcome),
            "{answer}; the effect returned {tool}"
        );
    }
}

#[test]
fn real_monitor_wakes_keep_their_requests_on_two_isolated_agents() {
    use ouro_daemon::{BackgroundScheduler, SchedulerConfig};

    for (name, skip) in [("fictional-fern", false), ("fictional-moss", true)] {
        let w = world_named(name);
        let model = Metered::new("fictional", "fictional-shell", None);
        w.chat(
            "cli",
            Trust::Family,
            &format!(
                "/tool shell {}",
                json!({
                    "command":"echo fictional", "wake_on":"exit"
                })
            ),
            &model,
        );
        let shell: Value = serde_json::from_str(&w.answer("cli")).unwrap();
        let watch = shell["watch_id"]
            .as_str()
            .expect("a real monitor was created");
        let daemon = Arc::new(w.daemon);
        let arc = daemon.arc_store().unwrap();
        let clock = w.clock.clone();
        let start = clock.now_ms();
        let scheduler = BackgroundScheduler::new(
            daemon.clone(),
            Arc::new(WakeRequests {
                usage: used(12, 3),
                reject_first: false,
                skip,
                tool: None,
                fail_after_tool: false,
            }),
            SchedulerConfig::default(),
        );
        crate::patience::until("the real monitor's wake completed", || {
            clock.advance(1_000);
            let report = scheduler.tick();
            assert!(report.errors.is_empty(), "{report:?}");
            arc.get_scheduled_task(watch).unwrap().unwrap().body.status == "completed"
        });
        let end = clock.now_ms();
        let sql = format!(
            "SELECT i.idempotency_key AS turn_id, c.id AS call_id, \
            c.input_tokens, c.cached_tokens, c.output_tokens, c.actual_model, t.outcome \
            FROM inbound_journal i JOIN turn_attempts t ON t.inbound_key=i.idempotency_key \
            LEFT JOIN model_calls c ON c.turn_id=i.idempotency_key \
            WHERE json_extract(i.payload,'$.session')='scheduled:{watch}' \
            AND i.received_at_ms BETWEEN {start} AND {end}"
        );
        let mut query =
            TurnRequest::new("reader", &format!("/tool arc_query {}", json!({"sql":sql})));
        query.trust = Trust::Family;
        daemon.run_turn(&query, &*model).unwrap();
        let w = World {
            daemon: Arc::try_unwrap({
                drop(scheduler);
                daemon
            })
            .ok()
            .expect("the scheduler stopped"),
            ..w
        };
        let answer: Value = serde_json::from_str(&w.answer("reader")).unwrap();
        let rows = answer["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{answer}");
        eprintln!("Real fictional monitor for {name}: {answer}");
        assert_eq!(rows[0]["outcome"], "rested", "{answer}");
        if skip {
            assert!(
                rows[0]["call_id"].is_null() && rows[0]["input_tokens"].is_null(),
                "{answer}"
            );
        } else {
            assert_eq!(rows[0]["input_tokens"], 12);
            assert_eq!(rows[0]["output_tokens"], 3);
            assert_eq!(rows[0]["actual_model"], "answered");
        }
        assert_eq!(arc.list_habit_receipts(Some(watch)).unwrap().len(), 1);
    }
}

#[test]
fn a_length_rejected_request_and_its_shorter_retry_keep_the_same_wake() {
    struct RefusesFirst(Mutex<Vec<usize>>);
    impl ModelExecutor for RefusesFirst {
        fn complete(
            &self,
            req: &ModelRequest,
            cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            let recording = cancel.dispatch_model("fictional-model", None, Some("fictional"));
            let mut sizes = self.0.lock().unwrap();
            sizes.push(req.messages.iter().map(|m| m.text().len()).sum());
            if sizes.len() == 1 {
                return Err(ModelError::ContextOverflow(
                    "fictional length rejection".into(),
                ));
            }
            drop(sizes);
            recording
                .report()
                .response(None, Some("fictional-actual"), None);
            Ok(recording.stream(Box::new(
                [
                    Ok(ModelEvent::Usage(Usage {
                        input_tokens: 9,
                        cache_read_tokens: 4,
                        output_tokens: 2,
                        ..Usage::default()
                    })),
                    Ok(ModelEvent::TextDelta("NO_REPLY".into())),
                    Ok(ModelEvent::Stop(ouro_core::StopReason::EndTurn)),
                ]
                .into_iter(),
            )))
        }
    }
    let w = world_named("fictional-fern");
    let seed = Metered::new("fictional", "fictional-model", None);
    for _ in 0..8 {
        w.chat(
            "scheduled:fictional-monitor",
            Trust::Family,
            &"fictional context ".repeat(200),
            &seed,
        );
    }
    let model = RefusesFirst(Mutex::default());
    let mut wake = TurnRequest::new("scheduled:fictional-monitor", "Inspect the stand-in.");
    wake.inbound_key = Some("length-rejected-wake".into());
    wake.trust = Trust::Family;
    let report = w.daemon.run_turn(&wake, &model).unwrap();
    assert_eq!(report.overflow_retries, 1, "{report:?}");
    let sizes = model.0.lock().unwrap();
    assert_eq!(sizes.len(), 2);
    assert!(sizes[1] < sizes[0], "{sizes:?}");
    let sql = "SELECT turn_id, input_tokens, cached_tokens, output_tokens, actual_model \
        FROM model_calls WHERE turn_id='length-rejected-wake' ORDER BY started_ms,id";
    w.chat(
        "reader",
        Trust::Family,
        &format!("/tool arc_query {}", json!({"sql":sql})),
        &seed,
    );
    let answer: Value = serde_json::from_str(&w.answer("reader")).unwrap();
    let rows = answer["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{answer}");
    assert!(rows.iter().any(|r| r["input_tokens"].is_null()), "{answer}");
    assert!(
        rows.iter().any(|r| r["input_tokens"] == 9
            && r["cached_tokens"] == 4
            && r["actual_model"] == "fictional-actual"),
        "{answer}"
    );
}

#[test]
fn a_job_shows_what_it_cost() {
    let w = world();
    // $4 and $20 for a million tokens.
    let opus = Metered::new("anthropic", "claude-opus-5-6", used(100_000, 10_000));
    w.tidy(&opus);
    w.clock.advance(3 * DAY);
    w.tidy(&opus);
    let sol = Metered::new("github-copilot", "gpt-5.6-sol", used(50_000, 0));
    w.chat("cli", Trust::Family, "hello", &sol);
    let costs = w.costs();

    let habit = row(&costs["this_month"], "job", "habit:tidy");
    assert_eq!(habit["calls"], 2);
    assert_eq!(habit["usd"], 1.2);
    assert_eq!(habit["tokens"]["output"], 20_000);
    assert_eq!(row(&costs["today"], "job", "habit:tidy")["usd"], 0.6);
    assert_eq!(row(&costs["today"], "job", "cli")["usd"], 0.2);
    assert_eq!(
        row(&costs["today"], "account", "github-copilot")["usd"],
        0.2
    );
    assert_eq!(
        row(&costs["this_month"], "model", "claude-opus-5-6")["usd"],
        1.2
    );
    assert_eq!(costs["this_month"]["by_job"][0]["job"], "habit:tidy");

    w.chat("sam", Trust::Friend, "/tool costs {}", &sol);
    let refused = w.answer("sam");
    assert!(!refused.contains("habit:tidy"), "{refused}");
}

#[test]
fn a_sub_agents_calls_and_those_after_an_approval_are_the_jobs_own() {
    let w = world();
    let model = Metered::new("anthropic", "claude-opus-5-6", used(1_000, 0));
    let shared = || Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let spawn_owner = Mutex::new(None);
    let ask = |text: String| {
        w.clock.advance(10);
        let turn = TurnRequest::new("cli", &text);
        let report = w.daemon.run_turn_arc(&turn, shared()).unwrap();
        if text.starts_with("/tool subagent_spawn ") {
            *spawn_owner.lock().unwrap() = Some(report.inbound_key);
        }
        serde_json::from_str::<Value>(&w.answer("cli")).unwrap()
    };
    let child = ask(format!("/tool subagent_spawn {}", json!({"task": "hello"})));
    let wait = json!({"id": child["id"], "timeout_ms": 60_000});
    let waited = ask(format!("/tool subagent_wait {wait}"));
    assert_eq!(waited["status"], "completed", "{waited}");
    let costs = w.costs();
    // Two for each turn and one for the sub-agent.
    assert_eq!(row(&costs["today"], "job", "cli")["calls"], 5);
    let jobs = costs["today"]["by_job"].as_array().unwrap();
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    w.chat(
        "child-reader",
        Trust::Family,
        &format!(
            "/tool arc_query {}",
            json!({
                "sql":format!("SELECT turn_id,session FROM model_calls WHERE turn_id='{}'",
                    spawn_owner.lock().unwrap().as_ref().unwrap())
            })
        ),
        &model,
    );
    let child_calls: Value = serde_json::from_str(&w.answer("child-reader")).unwrap();
    let rows = child_calls["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "{child_calls}");
    assert!(rows.iter().any(|r| r["session"] != "cli"), "{child_calls}");

    w.chat("pay", Trust::Family, "/tool send_money {}", &model);
    let asked = w.daemon.arc_store().unwrap().list_approvals(None).unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(row(&w.costs()["today"], "job", "pay")["calls"], 1);
    let yes = ApprovalAnswer {
        checkpoint_id: asked[0].id.clone(),
        digest: asked[0].digest.clone(),
        approved: true,
        actor_trust: Trust::Family,
    };
    let lane = TurnRequest::new("pay", "").lane;
    (w.daemon.decide_approval(&yes, None, lane, &*model)).unwrap();
    assert_eq!(row(&w.costs()["today"], "job", "pay")["calls"], 2);
    let sql = "SELECT c.turn_id, t.outcome FROM model_calls c \
               LEFT JOIN turn_attempts t ON t.inbound_key = c.turn_id WHERE c.session = 'pay'";
    w.chat(
        "reader",
        Trust::Family,
        &format!("/tool arc_query {}", json!({"sql":sql})),
        &model,
    );
    let answer: Value = serde_json::from_str(&w.answer("reader")).unwrap();
    let rows = answer["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["turn_id"], rows[1]["turn_id"]);
    assert!(rows.iter().all(|r| r["outcome"] == "acted"), "{answer}");
}

#[test]
fn a_child_spawned_after_approval_keeps_the_original_wake_not_the_approval_message() {
    struct AfterApproval {
        base: Arc<Metered>,
        approved_call: Mutex<Option<String>>,
    }
    impl ModelExecutor for AfterApproval {
        fn complete(
            &self,
            req: &ModelRequest,
            cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            let result = req
                .messages
                .last()
                .into_iter()
                .flat_map(|m| &m.content)
                .find_map(|b| match b {
                    ouro_core::ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        ..
                    } => Some((tool_use_id.as_str(), content.as_str())),
                    _ => None,
                });
            let tool = match result {
                Some((id, _)) if self.approved_call.lock().unwrap().as_deref() == Some(id) => {
                    Some((
                        "spawn-after-approval",
                        "subagent_spawn",
                        json!({"task":"Say a fictional hello."}),
                    ))
                }
                Some(("spawn-after-approval", text)) => {
                    let child: Value =
                        serde_json::from_str(ouro_core::outside::unmarked(text)).unwrap();
                    Some((
                        "wait-after-approval",
                        "subagent_wait",
                        json!({"id":child["id"],"timeout_ms":60_000}),
                    ))
                }
                _ => None,
            };
            let Some((id, name, input)) = tool else {
                return self.base.complete(req, cancel);
            };
            let recording = cancel.dispatch_model(self.base.model, None, Some(self.base.account));
            Ok(recording.stream(Box::new(
                [
                    Ok(ModelEvent::Usage(used(3, 1).unwrap())),
                    Ok(ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                        id, name, input,
                    ))),
                    Ok(ModelEvent::Stop(ouro_core::StopReason::ToolUse)),
                ]
                .into_iter(),
            )))
        }
    }
    let w = world_named("fictional-fern");
    let model = Arc::new(AfterApproval {
        base: Metered::new("fictional", "fictional-model", used(3, 1)),
        approved_call: Mutex::new(None),
    });
    let mut wake = TurnRequest::new("pay", "/tool send_money {}");
    wake.trust = Trust::Family;
    wake.inbound_key = Some("approved-owner".into());
    assert_eq!(
        w.daemon.run_turn_arc(&wake, model.clone()).unwrap().status,
        "awaiting_approval"
    );
    let approval = w
        .daemon
        .arc_store()
        .unwrap()
        .list_approvals(None)
        .unwrap()
        .remove(0);
    *model.approved_call.lock().unwrap() = Some(approval.tool_call.id.clone());
    let yes = ApprovalAnswer {
        checkpoint_id: approval.id,
        digest: approval.digest,
        approved: true,
        actor_trust: Trust::Family,
    };
    let mut continuation = TurnRequest::new("pay", "");
    continuation.trust = Trust::Family;
    continuation.inbound_key = Some("approval-message".into());
    let report = w
        .daemon
        .resume_with_cancel_arc(&continuation, &yes, model.clone(), CancelToken::new())
        .unwrap();
    assert_eq!(report.status, "completed");
    w.chat(
        "reader",
        Trust::Family,
        &format!(
            "/tool arc_query {}",
            json!({
                "sql":"SELECT c.turn_id,c.session,t.outcome FROM model_calls c \
                    LEFT JOIN turn_attempts t ON t.inbound_key=c.turn_id WHERE c.job='pay'"
            })
        ),
        &model.base,
    );
    let answer: Value = serde_json::from_str(&w.answer("reader")).unwrap();
    let rows = answer["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 5, "{answer}");
    assert!(
        rows.iter()
            .all(|r| r["turn_id"] == "approved-owner" && r["outcome"] == "acted"),
        "{answer}"
    );
    assert!(rows.iter().any(|r| r["session"] != "pay"), "{answer}");
}

#[test]
fn an_unknown_price_is_not_shown_as_zero() {
    let w = world();
    let new = Metered::new("github-copilot", "brand-new-1", used(1_000, 1_000));
    w.chat("cli", Trust::Family, "hello", &new);
    let costs = w.costs();
    let job = row(&costs["today"], "job", "cli");
    assert_eq!(job["usd"], "unknown");
    assert_eq!(job["tokens"]["input"], 1_000);
    // A provider that reports no tokens leaves both unknown.
    let asks = row(&costs["today"], "job", "asks");
    assert_eq!([&asks["usd"], &asks["tokens"]], ["unknown", "unknown"]);

    // Next to a known one it says how many calls the sum leaves out.
    let opus = Metered::new("anthropic", "claude-opus-5-6", used(100_000, 0));
    w.chat("cli", Trust::Family, "hello", &opus);
    let costs = w.costs();
    let job = row(&costs["today"], "job", "cli");
    assert_eq!(job["usd"], 0.4);
    assert_eq!(job["calls_with_unknown_price"], 1);
}

#[test]
fn a_cost_that_jumps_names_its_job() {
    let w = world();
    let model = Metered::new("anthropic", "claude-opus-5-6", used(50_000, 1_000));
    // Once a night for a week.
    for _ in 0..7 {
        w.tidy(&model);
        assert_eq!(model.told(), [""; 0]);
        w.clock.advance(DAY);
    }
    // Then it loops: twenty times an hour.
    let began = w.clock.now_ms();
    while model.told().is_empty() {
        assert!(
            w.clock.now_ms() < began + 60 * MINUTE,
            "not told within the hour"
        );
        w.clock.advance(3 * MINUTE);
        w.tidy(&model);
    }
    let told = model.told();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("`habit:tidy` made 1"), "{told:?}");
    assert!(told[0].contains("at list prices"), "{told:?}");

    // Once is enough for the habit. A chat later that morning hears it too, and a guest doesn't,
    // nor a group that isn't all Family.
    w.clock.advance(3 * MINUTE);
    w.tidy(&model);
    assert_eq!(model.told(), [""; 0]);
    w.clock.advance(5 * 60 * MINUTE);
    w.chat("sam", Trust::Friend, "good morning", &model);
    assert_eq!(model.told(), [""; 0]);
    let mut group = TurnRequest::new("club", "good morning");
    group.trust = Trust::Family;
    group.group = Some(Default::default());
    w.daemon.run_turn(&group, &*model).unwrap();
    assert_eq!(model.told(), [""; 0]);
    w.chat("cli", Trust::Family, "good morning", &model);
    assert!(
        model.told()[0].contains("`habit:tidy`"),
        "{:?}",
        model.told()
    );
}

#[test]
fn a_turn_that_loops_for_an_hour_is_told_of_its_own_cost() {
    let w = world();
    let usual = Metered::new("anthropic", "claude-opus-5-6", used(50_000, 1_000));
    for _ in 0..7 {
        w.tidy(&usual);
        w.clock.advance(DAY);
    }
    // One turn, and nothing else starts.
    let busy = Busy::new(&w, 3, 60);
    let shared = Arc::clone(&busy) as Arc<dyn ModelExecutor>;
    let run = run_habit_now_on_daemon(&w.daemon, shared, "tidy").unwrap();
    assert_eq!(run.status, "completed");
    let told = busy.told();
    let jumps: Vec<_> = (told.iter())
        .filter(|(_, line)| line.contains("cost jump: the job of this turn made"))
        .collect();
    assert_eq!(jumps.len(), 1, "{told:?}");
    assert!(jumps[0].0 <= 60, "{told:?}");
    assert!(jumps[0].1.contains("times its usual hour"), "{told:?}");
    // Its next turn that day isn't told again.
    let next = Busy::new(&w, 1, 5);
    let shared = Arc::clone(&next) as Arc<dyn ModelExecutor>;
    run_habit_now_on_daemon(&w.daemon, shared, "tidy").unwrap();
    assert_eq!(next.told(), []);
    w.tidy(&usual);
    assert_eq!(usual.told(), [""; 0]);
}

#[test]
fn a_long_turn_that_gets_somewhere_hears_once_what_it_has_used() {
    let w = world();
    let chat = |session: &str, trust, text: &str, model: &Arc<Busy>| {
        w.clock.advance(10);
        let mut turn = TurnRequest::new(session, text);
        turn.trust = trust;
        let shared = Arc::clone(model) as Arc<dyn ModelExecutor>;
        w.daemon.run_turn_arc(&turn, shared).unwrap();
    };
    let long = || Busy::new(&w, 10, 11);
    // Three calls of 51,000, 61,000 and 71,000 tokens, at $4 and $20 for a million.
    let once = |busy: &Busy| {
        let told = busy.told();
        assert_eq!(told.len(), 1, "{told:?}");
        let (minute, line) = &told[0];
        assert_eq!(*minute, 30, "{line}");
        for part in ["3 model calls", "30 minutes", "183K tokens, $0.78"] {
            assert!(line.contains(part), "{part}: {line}");
        }
        line.clone()
    };

    let short = Busy::new(&w, 10, 3);
    chat("quick", Trust::Family, BUSY, &short);
    assert_eq!(short.told(), []);

    let family = long();
    chat("cli", Trust::Family, BUSY, &family);
    assert!(once(&family).contains("`costs`"));

    // Another agent's small question, at a trust that may not call `costs`.
    let guest = long();
    chat("peer", Trust::Friend, BUSY, &guest);
    let line = once(&guest);
    assert!(
        line.contains("not for the chat") && !line.contains("`costs`"),
        "{line}"
    );

    // Family asks, and someone else reads the answer.
    let group = long();
    w.clock.advance(10);
    let mut turn = TurnRequest::new("group", BUSY);
    turn.trust = Trust::Family;
    turn.group = Some(GroupChat {
        name: None,
        participants: vec![Participant {
            handle: "+15550100001".into(),
            friend: None,
            saved: None,
        }],
    });
    let shared = Arc::clone(&group) as Arc<dyn ModelExecutor>;
    w.daemon.run_turn_arc(&turn, shared).unwrap();
    assert!(once(&group).contains("not for the chat"));

    // The first look at finished work hears nothing else of what goes on.
    let look = long();
    chat("scheduled:first-look-job-1", Trust::Family, BUSY, &look);
    assert!(once(&look).contains("not for the chat"));

    let child = long();
    let spawn = format!("/tool subagent_spawn {}", json!({"task": BUSY}));
    chat("lead", Trust::Family, &spawn, &child);
    let id = serde_json::from_str::<Value>(&w.answer("lead")).unwrap()["id"].clone();
    let wait = json!({"id": id, "timeout_ms": 60_000});
    chat(
        "lead",
        Trust::Family,
        &format!("/tool subagent_wait {wait}"),
        &child,
    );
    once(&child);
}

#[test]
fn a_turn_that_goes_on_after_an_approval_is_told_of_its_own_cost() {
    let w = world();
    let usual = Metered::new("anthropic", "claude-opus-5-6", used(50_000, 1_000));
    for _ in 0..7 {
        w.chat("pay", Trust::Family, BUSY, &usual);
        w.clock.advance(DAY);
    }
    w.chat("pay", Trust::Family, "/tool send_money {}", &usual);
    let asked = w.daemon.arc_store().unwrap().list_approvals(None).unwrap();
    let yes = ApprovalAnswer {
        checkpoint_id: asked[0].id.clone(),
        digest: asked[0].digest.clone(),
        approved: true,
        actor_trust: Trust::Family,
    };
    // All in one moment: the fake clock would run past the approval's lease, which renews in real
    // time.
    let approved = Busy::new(&w, 0, 40);
    let lane = TurnRequest::new("pay", "").lane;
    (w.daemon.decide_approval(&yes, None, lane, &*approved)).unwrap();
    let told = approved.told();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].1.contains("cost jump: the job of this turn made"));
}
