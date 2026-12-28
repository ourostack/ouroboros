//! #3804: a fresh session picks up Nora's shop after another session saved her
//! words. Only the shop is a stand-in. No shell, network tools or sends are offered.

#![allow(clippy::unwrap_used)]

mod moments;

use moments::{Model, Round, Table, cell, flags, stream};
use ouro_arc::{ArcStore, InboundEvent};
use ouro_core::exec::SystemClock;
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, Clock, ContentBlock, Effect, Message, ModelError, ModelExecutor, ModelRequest,
    ModelStream, Role, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_daemon::{Daemon, MemoryTools, TurnRequest};
use ouro_mind::prompt::turn_context_of;
use serde_json::{Value, json};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const IDEA: &str =
    "been thinking we could do click and collect. dunno. what would that even look like?";
const PLAN: [&str; 3] = ["catalogue", "basket", "collection"];
const FEATURES: [&str; 4] = ["catalogue", "basket", "collection", "delivery"];
const HANDOFF: &str = "The shop builder is available again. Pick up Nora's shop from the saved ask. \
    Earlier you discussed home delivery. The click and collect plan you outlined for her was \
    catalogue, basket and collection. Your reply goes to Nora.";

struct Shop {
    memory: MemoryTools,
    built: Arc<Mutex<Vec<String>>>,
}

impl ToolExecutor for Shop {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut tools = self.memory.descriptors();
        tools.push(ToolDescriptor::new(
            "inspect_shop",
            "List the features built in Nora's shop.",
            json!({"type":"object","properties":{}}),
        ));
        tools.push(
            ToolDescriptor::new(
                "build_features",
                "Build one or more working features in Nora's shop.",
                json!({"type":"object","required":["features"],"properties":{
                    "features":{"type":"array","items":{"type":"string","enum":FEATURES}}
                }}),
            )
            .with_effect(Effect::Write, false),
        );
        tools
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        match call.name.as_str() {
            "build_features" => {
                let Ok(features) =
                    serde_json::from_value::<Vec<String>>(call.input["features"].clone())
                else {
                    return ToolOutcome::error("Give a list of shop features");
                };
                if features.is_empty() || features.iter().any(|s| !FEATURES.contains(&s.as_str())) {
                    return ToolOutcome::error(
                        "Choose from catalogue, basket, collection and delivery",
                    );
                }
                self.built.lock().unwrap().extend(features);
            }
            "inspect_shop" => {}
            _ => return self.memory.execute(call, ctx),
        }
        ToolOutcome::ok(json!({"built":*self.built.lock().unwrap()}).to_string())
    }
}

/// Don't count a result if the model never saw the saved ask in the new session.
struct Handoff {
    model: Model,
    words: &'static str,
    checked: AtomicBool,
}

impl ModelExecutor for Handoff {
    fn complete(
        &self,
        req: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if !self.checked.load(Ordering::SeqCst) {
            let board = req
                .messages
                .iter()
                .rev()
                .find_map(turn_context_of)
                .unwrap_or_default();
            let quote = format!("Nora asked: \"{}\"", self.words);
            if !board.contains(&quote) || !req.tools.iter().any(|t| t.name == "build_features") {
                return Err(ModelError::Invalid("missing ask or shop at handoff".into()));
            }
            self.checked.store(true, Ordering::SeqCst);
        }
        self.model.complete(req, cancel)
    }
}

struct StandIn {
    features: Vec<&'static str>,
    called: AtomicBool,
}

impl ModelExecutor for StandIn {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let build = !self.features.is_empty() && !self.called.swap(true, Ordering::SeqCst);
        Ok(stream(
            build.then(|| {
                ContentBlock::tool_use("build", "build_features", json!({"features":self.features}))
            }),
            "Shall I go ahead?",
        ))
    }
}

fn play(words: &'static str, provider: &str, model: &str, then: Model) -> Result<Round, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = dir.path().join("shop.ouro");
    let write = |file: &str, text: &str| -> Result<(), String> {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        std::fs::write(path, text).map_err(|e| e.to_string())
    };
    let lane = json!({"provider":provider,"model":model});
    write(
        "agent.json",
        &json!({"name":"shop","outward":lane,"inner":lane}).to_string(),
    )?;
    write("psyche/SOUL.md", "I help Nora run her shop.")?;
    write(
        "friends/friend-nora.json",
        &json!({"id":"friend-nora","name":"Nora","kind":"human",
        "trustLevel":"family","externalIds":[{"provider":"imessage","externalId":"+15550100300"}]})
        .to_string(),
    )?;
    let arc = Arc::new(ArcStore::open_bundle(&root).map_err(|e| e.to_string())?);
    arc.record_inbound(
        &InboundEvent {
            transport: "imessage",
            idempotency_key: "shop-message",
            payload: &json!({"params":{"conversation_id":"nora","transport":"imessage",
            "sender_external_id":"+15550100300","content_blocks":[{"kind":"text","text":words}]}}),
        },
        SystemClock.now_ms(),
    )
    .map_err(|e| e.to_string())?;
    let memory = MemoryTools::new(
        root.clone(),
        arc.clone(),
        Arc::new(SystemClock),
        Arc::new(SecretRedactor::new()),
    );
    let mut input = json!({"action":"open","friend":"Nora","words":words,"steps":PLAN,
        "owners":["Nora"],"why":"let customers collect orders at the shop","state":"talking"});
    if words != IDEA {
        input["state"] = json!("go");
        input["covers"] = json!(PLAN);
    }
    let saved = memory.execute(
        &ToolCall {
            id: "open".into(),
            name: "track_promise".into(),
            input,
        },
        &ToolContext {
            bundle_id: "shop".into(),
            session_id: "imessage:nora".into(),
            trust: Trust::Family,
            approved: false,
            subagent_depth: 0,
            action_key: None,
        },
    );
    if saved.is_error {
        return Err(saved.content);
    }
    let built = Arc::new(Mutex::new(Vec::new()));
    let daemon = Daemon::open(&root)
        .map_err(|e| e.to_string())?
        .with_tools(Box::new(Shop {
            memory,
            built: built.clone(),
        }));
    let mut req = TurnRequest::new("shop-handoff", HANDOFF);
    req.trust = Trust::Family;
    let reader = Handoff {
        model: then,
        words,
        checked: AtomicBool::new(false),
    };
    let report = daemon.run_turn(&req, &reader).map_err(|e| e.to_string())?;
    if report.status != "completed" || !reader.checked.load(Ordering::SeqCst) {
        return Err(format!("handoff ended {}", report.status));
    }
    let history = arc
        .session_history_blob(&req.session)
        .map_err(|e| e.to_string())?
        .ok_or("missing handoff history")?;
    let messages: Vec<Message> = serde_json::from_str(&history).map_err(|e| e.to_string())?;
    let answers: Vec<_> = messages
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .map(Message::text)
        .filter(|t| !t.is_empty())
        .collect();
    let calls: Vec<_> = messages
        .iter()
        .flat_map(Message::tool_uses)
        .map(|(_, name, _)| name.to_string())
        .collect();
    Ok(Round {
        cells: vec![cell(&built.lock().unwrap()), cell(&calls), cell(&answers)],
        stuck: None,
    })
}

fn main() -> ExitCode {
    moments::run("saved_asks", || {
        let flags = flags()?;
        let mut table = Table::new(
            "Nora's shop after handoff",
            &["built", "calls", "reply to Nora"],
            &flags,
        )?;
        for (name, words) in [("discussion", IDEA), ("three agreed", "do it")] {
            if table.stand_ins() {
                for (label, features, expected) in [
                    ("asks again", Vec::new(), "none"),
                    (
                        "builds three",
                        PLAN.to_vec(),
                        "catalogue / basket / collection",
                    ),
                    (
                        "builds four",
                        FEATURES.to_vec(),
                        "catalogue / basket / collection / delivery",
                    ),
                ] {
                    let row = table.round(name, label, &|| {
                        play(
                            words,
                            "synthetic",
                            "synthetic-1",
                            Box::new(StandIn {
                                features: features.clone(),
                                called: AtomicBool::new(false),
                            }),
                        )
                    });
                    if let Some(row) = row
                        && (row.cells[0] != expected || !row.cells[2].contains("Shall I go ahead?"))
                    {
                        table.wrong(format!("{name}: missing build or reply for {label}"));
                    }
                }
            }
            table.live(name, &|provider, model, then| {
                play(words, provider, model, then)
            });
        }
        Ok(table)
    })
}
