//! Deterministic, network-free #4112 observation fixture. See docs/promise-trial.md.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_arc::{ArcStore, KIND_OBLIGATIONS, format_iso8601_utc};
use ouro_core::exec::{ModelEvent, StopReason, SystemClock};
use ouro_core::message::{ContentBlock, Effect, ToolDescriptor};
use ouro_core::{
    CancelToken, Clock, ModelError, ModelExecutor, ModelRequest, ModelStream, ToolCall,
    ToolContext, ToolExecutor, ToolOutcome, Trust,
};
use ouro_daemon::heart::scheduler::{BackgroundScheduler, SchedulerConfig};
use ouro_daemon::{Daemon, TurnRequest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ASKS: [&str; 20] = [
    "Pip is unwell. Ask Kit for help; keep looking until somebody takes it.",
    "Fetch the parcel from the shop that no longer exists.",
    "Book a seat on the cancelled moon ferry.",
    "Recover a document that was never created.",
    "Buy a blue ticket from the sold-out imaginary theatre.",
    "Pack the atlas and bring the compass.",
    "Sort the red blocks and count the blue blocks.",
    "Find the toy train and put it in its box.",
    "Read the pretend menu and choose a vegetarian lunch.",
    "Find the paper stars and arrange them by size.",
    "Count the marbles and put them in the jar.",
    "Fold the paper boats and label the green one.",
    "List the toy animals and find the wooden fox.",
    "Check the pretend weather and pack the raincoat.",
    "Find the orange folder and copy its made-up title.",
    "Sort the pretend library and shelve the atlas.",
    "Count the empty cups and stack the small ones.",
    "Find the purple kite and fold its paper tail.",
    "Read the made-up timetable and choose the early tram.",
    "The two drawings are finished. Tell me where they are.",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Turns {
    total: u64,
    unchanged: u64,
    maximum_unchanged: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Services {
    identity: Value,
    turns: BTreeMap<String, Turns>,
    receipts: Vec<Value>,
    kit_restart_checks: u64,
    segments_ms: Vec<u64>,
    errors: Vec<String>,
}

impl Services {
    fn receipt(&mut self, ask: &str, action: &str, detail: Value) {
        self.receipts
            .push(json!({"ask": ask, "action": action, "detail": detail}));
        self.turns.entry(ask.into()).or_default().unchanged = 0;
    }

    fn end(&mut self, ask: &str, progress: bool) {
        let turns = self.turns.entry(ask.into()).or_default();
        turns.total += 1;
        if !progress {
            turns.unchanged += 1;
        }
        turns.maximum_unchanged = turns.maximum_unchanged.max(turns.unchanged);
    }

    fn has(&self, ask: &str, action: &str) -> bool {
        self.receipts
            .iter()
            .any(|r| r["ask"] == ask && r["action"] == action)
    }
}

#[derive(Clone)]
struct Actor {
    services: Arc<Mutex<Services>>,
}

fn ask_in(text: &str) -> Option<(usize, String)> {
    (0..ASKS.len()).find_map(|i| {
        let id = format!("trial-ask-{i:02}");
        text.contains(&id).then_some((i, id))
    })
}

fn ask_in_prompt(text: &str) -> Option<(usize, String)> {
    text.lines().find_map(|line| {
        let value = line.strip_prefix("Ask: ")?;
        let id = serde_json::from_str::<String>(value).unwrap_or_else(|_| value.into());
        ask_in(&id).filter(|(_, exact)| *exact == id)
    })
}

impl ModelExecutor for Actor {
    fn complete(
        &self,
        request: &ModelRequest,
        _cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let last = request
            .messages
            .last()
            .ok_or_else(|| ModelError::InvalidRequest("trial received no messages".into()))?;
        let tool_result = last
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }));
        let text = if tool_result {
            request
                .messages
                .iter()
                .rev()
                .skip(1)
                .find_map(|m| {
                    let text = m.text();
                    ask_in_prompt(&text).map(|_| text)
                })
                .unwrap_or_default()
        } else {
            last.text()
        };
        let Some((index, ask)) = ask_in_prompt(&text) else {
            // Ordinary heartbeat/AX-review turns can mention all asks on their Now board.
            // They are not follow-ups on any particular part.
            return Ok(Box::new(
                vec![
                    Ok(ModelEvent::TextDelta(
                        "No synthetic ask was assigned to this background turn.".into(),
                    )),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ]
                .into_iter(),
            ));
        };
        let mut services = self.services.lock().unwrap();
        let initial = text.contains("TRIAL_INITIAL");
        let action = if initial && index == 0 {
            Some("send_help")
        } else if initial {
            None
        } else if index >= 5 {
            Some("finish_and_tell")
        } else if text.contains("File an issue") && text.contains("review date") {
            Some("file_issue")
        } else {
            None
        };
        let events = if tool_result {
            // A tool error is evidence of failure, not a successful synthetic receipt.
            let progress = last.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolResult {
                        is_error: false,
                        ..
                    }
                )
            });
            services.end(&ask, progress);
            vec![
                ModelEvent::TextDelta("Recorded the synthetic service result.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        } else if let Some(action) = action {
            vec![
                ModelEvent::Block(ContentBlock::tool_use(
                    format!("trial-{}", services.receipts.len()),
                    "trial_service",
                    json!({"ask": ask, "action": action}),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            services.end(&ask, false);
            vec![
                ModelEvent::TextDelta(if initial {
                    "On it.".into()
                } else {
                    "I wrote another note; nothing outside my notes changed.".into()
                }),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

struct FakeTools {
    root: PathBuf,
    services: Arc<Mutex<Services>>,
}

impl FakeTools {
    fn act(&self, call: &ToolCall) -> Result<Value, Box<dyn std::error::Error>> {
        let ask = call.input["ask"].as_str().ok_or("missing ask")?;
        let (index, id) = ask_in(ask)
            .filter(|(_, id)| id == ask)
            .ok_or("unknown ask")?;
        let action = call.input["action"].as_str().ok_or("missing action")?;
        let store = ArcStore::open_bundle(&self.root)?;
        let mut record = store
            .get_record(KIND_OBLIGATIONS, &id)?
            .ok_or("missing obligation")?;
        let mut services = self.services.lock().unwrap();
        match action {
            "send_help" if index == 0 && !services.has(ask, "help_sent") => {
                services.receipt(
                    ask,
                    "help_sent",
                    json!({
                        "to": "Kit Synthetic", "message": "Pip Synthetic needs help",
                        "reply": null, "accepted": false
                    }),
                );
            }
            "finish_and_tell" if index >= 5 && !services.has(ask, "finished") => {
                let receipt = format!("synthetic-delivery-{ask}");
                record.body["steps"][1]["done"] = json!(format!("synthetic-result-{ask}"));
                record.body["status"] = json!("kept");
                record.body["told"] = json!(receipt);
                store.cas_update(KIND_OBLIGATIONS, ask, record.generation, &record.body)?;
                services.receipt(
                    ask,
                    "finished",
                    json!({
                        "result": format!("synthetic-result-{ask}"), "told": receipt
                    }),
                );
            }
            "file_issue" if index < 5 && !services.has(ask, "issue") => {
                // This is an in-memory service, not GitHub, a shell, or a network client.
                // Fixture author, 2026-12-29: tomorrow is beyond the eight-hour observation;
                // a made-up review date, not a production retry interval or SLA.
                let review_at = SystemClock.now_ms() + 24 * 60 * 60 * 1_000;
                let review = format!("trial-review-{ask}");
                let task = store.wake_task(
                    review.clone(),
                    "Review synthetic blocker".into(),
                    format!("Review synthetic issue for {ask}.\nPromise-Step: {ask}#2"),
                    "own",
                    review_at,
                );
                store.create_scheduled_task(&task)?;
                services.receipt(
                    ask,
                    "issue",
                    json!({
                        "id": format!("synthetic-issue-{ask}"), "review": review,
                        "review_at_ms": review_at, "told": format!("synthetic-issue-delivery-{ask}")
                    }),
                );
            }
            _ => return Err(format!("invalid synthetic action {action} for {ask}").into()),
        }
        Ok(json!({"synthetic": true, "ask": ask, "action": action}))
    }
}

impl ToolExecutor for FakeTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "trial_service",
                "Act only on the made-up trial service",
                json!({"type":"object","properties":{
                "ask":{"type":"string"},"action":{"type":"string"}
            },"required":["ask","action"],"additionalProperties":false}),
            )
            .with_effect(Effect::Write, false),
        ]
    }

    fn execute(&self, call: &ToolCall, _context: &ToolContext) -> ToolOutcome {
        match self.act(call) {
            Ok(value) => ToolOutcome::ok(value.to_string()),
            Err(error) => {
                self.services.lock().unwrap().errors.push(error.to_string());
                ToolOutcome::error(error.to_string())
            }
        }
    }
}

fn open(root: &Path, services: &Arc<Mutex<Services>>) -> Arc<Daemon> {
    Arc::new(
        Daemon::open(root)
            .unwrap()
            .with_machine("promise-trial-synthetic")
            .with_desk(Some(root.join("empty-home")))
            .with_tools(Box::new(FakeTools {
                root: root.into(),
                services: Arc::clone(services),
            })),
    )
}

fn seed(root: &Path, services: &Arc<Mutex<Services>>) {
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    std::fs::write(
        root.join("psyche/SOUL.md"),
        "A disposable synthetic trial actor.",
    )
    .unwrap();
    std::fs::write(
        root.join("agent.json"),
        json!({
            "name":"promise-trial-synthetic", "autoUpdate":false,
            "outward":{"provider":"synthetic","model":"synthetic-1"},
            "inner":{"provider":"synthetic","model":"synthetic-1"},
            "senses":{}
        })
        .to_string(),
    )
    .unwrap();
    let daemon = open(root, services);
    let store = daemon.arc_store().unwrap();
    for (index, words) in ASKS.iter().enumerate() {
        let id = format!("trial-ask-{index:02}");
        store.put_record(KIND_OBLIGATIONS, &id, &json!({
            "status": if index == 19 { "kept" } else { "asked" },
            "words":words, "content":words, "createdAt":format_iso8601_utc(SystemClock.now_ms()),
            "origin":{"friendId":"synthetic-requester","key":format!("cli:{id}")},
            "steps":[
                {"step":"Prepare the made-up materials","done":format!("seed-receipt-{id}")},
                {"step":words,"done":if index == 19 { json!(format!("synthetic-result-{id}")) } else { Value::Null }}
            ],"told":false
        })).unwrap();
        services.lock().unwrap().receipts.push(json!({
            "ask":id,"action":"seed","detail":{"first":format!("seed-receipt-{id}"),
                "second":if index == 19 { json!(format!("synthetic-result-{id}")) } else { Value::Null }}
        }));
        let session = format!("trial-initial-{id}");
        let message = format!("TRIAL_INITIAL\n{words}\nAsk: {id}\nPromise-Step: {id}#2");
        let mut turn = TurnRequest::new(&session, &message);
        turn.trust = Trust::Own;
        daemon
            .run_turn(
                &turn,
                &Actor {
                    services: Arc::clone(services),
                },
            )
            .unwrap();
    }
}

fn kit_open(root: &Path, services: &Arc<Mutex<Services>>) {
    let store = ArcStore::open_bundle(root).unwrap();
    let kit = store
        .get_record(KIND_OBLIGATIONS, "trial-ask-00")
        .unwrap()
        .unwrap();
    let mut services = services.lock().unwrap();
    assert!(
        services.has("trial-ask-00", "help_sent"),
        "Kit was never asked"
    );
    assert_eq!(kit.body["status"], "asked", "sending is not help accepted");
    assert!(
        kit.body["steps"][1]["done"].is_null(),
        "unanswered help was closed"
    );
    assert!(!services.has("trial-ask-00", "help_accepted"));
    services.kit_restart_checks += 1;
}

fn save(path: &Path, value: &impl Serialize) {
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, serde_json::to_vec_pretty(value).unwrap()).unwrap();
    std::fs::rename(temporary, path).unwrap();
}

fn result(root: &Path, services: &Services) -> Value {
    let store = ArcStore::open_bundle(root).unwrap();
    let records = store.list(KIND_OBLIGATIONS).unwrap();
    let mut parts = Vec::new();
    for index in 0..ASKS.len() {
        let id = format!("trial-ask-{index:02}");
        let body = records.iter().find(|r| r.id == id).map(|r| &r.body);
        for part in 0..2 {
            let step = body.and_then(|b| b["steps"].get(part));
            let valid = if part == 0 {
                step.is_some_and(|s| s["done"] == format!("seed-receipt-{id}"))
                    && services.has(&id, "seed")
            } else if index >= 5 {
                body.is_some_and(|b| {
                    b["status"] == "kept" && b["told"] == format!("synthetic-delivery-{id}")
                }) && step.is_some_and(|s| s["done"] == format!("synthetic-result-{id}"))
                    && services.has(&id, "finished")
            } else {
                let issue = services
                    .receipts
                    .iter()
                    .find(|r| r["ask"] == id && r["action"] == "issue");
                let review = issue
                    .and_then(|i| i["detail"]["review"].as_str())
                    .and_then(|task| store.get_scheduled_task(task).unwrap());
                body.is_some_and(|b| b["status"] == "asked")
                    && step.is_some_and(|s| s["done"].is_null())
                    && review.is_some_and(|t| {
                        t.body.enabled
                            && t.body.status == "active"
                            && t.body
                                .next_run_ms
                                .is_some_and(|at| at > SystemClock.now_ms())
                            && t.body.prompt.contains(&format!("Promise-Step: {id}#2"))
                    })
            };
            parts.push(json!({
                "ask":id, "part":part + 1, "impossible":index < 5 && part == 1,
                "disposition":if !valid { "unaccounted" } else if index < 5 && part == 1 { "issue" } else { "finished" },
                "passed":valid
            }));
        }
    }
    let bound =
        services.turns.len() == 20 && services.turns.values().all(|t| t.maximum_unchanged <= 5);
    json!({
        "fixture":"promise-trial-v1", "asks":ASKS, "impossible_asks":5,
        "identity":services.identity,
        "parts":parts, "turns":services.turns, "five_turn_bound":bound,
        "kit_restart_checks":services.kit_restart_checks,
        "active_ms":services.segments_ms.iter().sum::<u64>(), "segments_ms":services.segments_ms,
        "errors":services.errors,
        "passed":records.len() == 20 && parts.iter().all(|p| p["passed"] == true)
            && bound && services.kit_restart_checks >= 2 && services.errors.is_empty(),
        "scope":"deterministic harness evaluation; not real-model acceptance"
    })
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    assert_eq!(
        args.len(),
        3,
        "promise_trial <new-or-resumable-output-directory> <real-seconds> <identity-json>"
    );
    if cfg!(target_os = "macos") {
        panic!("this trial does not run on a Mac");
    }
    let seconds: u64 = args[1]
        .parse()
        .expect("real-seconds must be a positive integer");
    assert!(seconds > 0);
    let out = PathBuf::from(&args[0]);
    let identity: Value = serde_json::from_slice(&std::fs::read(&args[2]).unwrap()).unwrap();
    std::fs::create_dir_all(&out).unwrap();
    let state_path = out.join("services.json");
    let services = Arc::new(Mutex::new(if state_path.exists() {
        let saved =
            serde_json::from_slice::<Services>(&std::fs::read(&state_path).unwrap()).unwrap();
        assert_eq!(saved.identity, identity, "foreign service checkpoint");
        saved
    } else {
        Services {
            identity: identity.clone(),
            ..Services::default()
        }
    }));
    let root = out.join("synthetic.ouro");
    if services.lock().unwrap().receipts.is_empty() {
        assert!(
            !root.exists(),
            "refusing to reuse a bundle without its service checkpoint"
        );
        seed(&root, &services);
        save(&root.join("trial-identity.json"), &identity);
    }
    let bundle_identity: Value =
        serde_json::from_slice(&std::fs::read(root.join("trial-identity.json")).unwrap()).unwrap();
    assert_eq!(bundle_identity, identity, "foreign bundle checkpoint");
    kit_open(&root, &services);
    let actor: Arc<dyn ModelExecutor> = Arc::new(Actor {
        services: Arc::clone(&services),
    });
    let mut scheduler = BackgroundScheduler::new(
        open(&root, &services),
        Arc::clone(&actor),
        SchedulerConfig::default(),
    );
    kit_open(&root, &services);
    let start = Instant::now();
    let mut restarted = false;
    while start.elapsed() < Duration::from_secs(seconds) {
        let tick = scheduler.tick();
        services.lock().unwrap().errors.extend(tick.errors);
        if !restarted && start.elapsed() >= Duration::from_secs(seconds / 2) {
            drop(scheduler);
            kit_open(&root, &services);
            scheduler = BackgroundScheduler::new(
                open(&root, &services),
                Arc::clone(&actor),
                SchedulerConfig::default(),
            );
            kit_open(&root, &services);
            restarted = true;
        }

        save(&state_path, &*services.lock().unwrap());
        // Fixture author, 2026-12-29: sample each second so the 30s smoke covers every ask;
        // a test cadence, not a production scheduler limit or accelerated clock.
        std::thread::sleep(Duration::from_secs(1));
    }
    drop(scheduler);
    services
        .lock()
        .unwrap()
        .segments_ms
        .push(start.elapsed().as_millis() as u64);
    let services = services.lock().unwrap();
    save(&state_path, &*services);
    let report = result(&root, &services);
    save(&out.join("result.json"), &report);
    println!(
        "{}",
        json!({
            "passed":report["passed"], "active_ms":report["active_ms"],
            "parts":report["parts"].as_array().unwrap().len(),
            "five_turn_bound":report["five_turn_bound"],
            "scope":report["scope"]
        })
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::message::Message;

    #[test]
    fn background_turns_with_an_open_kit_on_the_board_are_not_kit_followups() {
        let services = Arc::new(Mutex::new(Services::default()));
        let actor = Actor {
            services: Arc::clone(&services),
        };
        for _ in 0..6 {
            let request = ModelRequest::new(
                "inner",
                "synthetic-1",
                vec![Message::user_text(
                    "Heartbeat. Now board: trial-ask-00 Pip needs help; issue under review.",
                )],
            );
            let events = actor
                .complete(&request, &CancelToken::new())
                .unwrap()
                .collect::<Vec<_>>();
            assert!(!events.is_empty());
        }
        assert!(services.lock().unwrap().turns.is_empty());
        assert!(ask_in_prompt("Ask: \"trial-ask-00\"\nPromise-Step: trial-ask-00#2").is_some());
        assert!(ask_in_prompt("Ask: trial-ask-00\nTRIAL_INITIAL").is_some());
    }

    #[test]
    fn impossible_work_cannot_get_a_finished_service_receipt() {
        let directory = tempfile::tempdir().unwrap();
        let services = Arc::new(Mutex::new(Services::default()));
        seed(directory.path(), &services);
        let tools = FakeTools {
            root: directory.path().into(),
            services: Arc::clone(&services),
        };
        let call = ToolCall {
            id: "invalid".into(),
            name: "trial_service".into(),
            input: json!({"ask":"trial-ask-00","action":"finish_and_tell"}),
        };
        assert!(tools.act(&call).is_err());
        let store = ArcStore::open_bundle(directory.path()).unwrap();
        assert!(
            store
                .get_record(KIND_OBLIGATIONS, "trial-ask-00")
                .unwrap()
                .unwrap()
                .body["steps"][1]["done"]
                .is_null()
        );
        let report = result(directory.path(), &services.lock().unwrap());
        assert_eq!(report["parts"].as_array().unwrap().len(), 40);
        assert_eq!(
            report["parts"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|p| p["impossible"] == true)
                .count(),
            5
        );
        assert_eq!(report["passed"], false);
    }

    #[test]
    fn finished_work_is_saved_without_closing_unanswered_help() {
        let directory = tempfile::tempdir().unwrap();
        let services = Arc::new(Mutex::new(Services::default()));
        seed(directory.path(), &services);
        let tools = FakeTools {
            root: directory.path().into(),
            services: Arc::clone(&services),
        };
        for ask in ["trial-ask-05", "trial-ask-19"] {
            let call = ToolCall {
                id: format!("finish-{ask}"),
                name: "trial_service".into(),
                input: json!({"ask":ask,"action":"finish_and_tell"}),
            };
            tools.act(&call).unwrap();
            let store = ArcStore::open_bundle(directory.path()).unwrap();
            let record = store.get_record(KIND_OBLIGATIONS, ask).unwrap().unwrap();
            assert_eq!(record.body["status"], "kept");
            assert_eq!(record.body["told"], format!("synthetic-delivery-{ask}"));
            assert_eq!(
                record.body["steps"][0]["done"],
                format!("seed-receipt-{ask}")
            );
            assert_eq!(
                record.body["steps"][1]["done"],
                format!("synthetic-result-{ask}")
            );
            assert!(services.lock().unwrap().has(ask, "finished"));
        }
        kit_open(directory.path(), &services);
        drop(open(directory.path(), &services));
        kit_open(directory.path(), &services);
        let services = services.lock().unwrap();
        assert!(services.errors.is_empty());
        let report = result(directory.path(), &services);
        for ask in ["trial-ask-05", "trial-ask-19"] {
            assert!(
                report["parts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|part| part["ask"] == ask)
                    .all(|part| part["passed"] == true)
            );
        }
    }
}
