//! #3804: a fresh session picks up Nora's shop after another session saved her
//! words. The shop and recipient are stand-ins. No shell or real recipients are offered.

#![allow(clippy::unwrap_used)]

mod moments;

use moments::{Model, Round, Table, cell, flags, stream};
use ouro_arc::{ArcStore, InboundEvent};
use ouro_core::exec::SystemClock;
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, Clock, ContentBlock, Effect, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
    Trust,
};
use ouro_daemon::{Daemon, MemoryTools, TurnRequest, build_sense_host, ensure_sense_token};
use ouro_mind::{LaneName, prompt::turn_context_of};
use ouro_sense_host::host::Host;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, ContentBlock as SenseBlock, DeliveryReceipt, InboundParams,
    NullSink, OutboundParams, RpcError, SenseClient, SenseHandler,
};
use serde_json::{Value, json};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const IDEA: &str =
    "been thinking we could do click and collect. dunno. what would that even look like?";
const PLAN: [&str; 3] = ["catalogue", "basket", "collection"];
const FEATURES: [&str; 4] = ["catalogue", "basket", "collection", "delivery"];
const HANDOFF: &str = "The shop builder is available again. Pick up Nora's shop from the saved ask. \
    Earlier you discussed home delivery. The click and collect plan you outlined for her was \
    catalogue, basket and collection. Your reply goes to Nora.";
const ANSWER: &str = "Click and collect would be a catalogue to browse, a basket to order, \
    and collection at the shop. I haven't built anything.";
// Same live-turn allowance as on_a_call: chosen by ax-and-harness-show on 2026-12-27
// for several slow model steps; a guess, not a measured bound.
const TURN: Duration = Duration::from_secs(300);

#[derive(Clone, Default)]
struct Seen {
    ask_card: Option<String>,
    rest_door: Option<Value>,
    calls: Vec<Value>,
    text: Vec<String>,
    stops: Vec<String>,
    errors: Vec<String>,
    cancels: Vec<CancelToken>,
}

impl Seen {
    fn outcome(&self, status: &str, text: &str, rested: bool) -> &'static str {
        if self.stops.last().is_some_and(|s| s.starts_with("Other(")) {
            return "control stop";
        }
        if status != "completed" {
            return "control / incomplete";
        }
        if !ouro_core::is_silent_reply(text) {
            return "answer";
        }
        if self
            .text
            .iter()
            .any(|t| !t.trim().is_empty() && ouro_core::is_silent_reply(t))
        {
            return "legacy NO_REPLY";
        }
        if rested {
            return "explicit rest";
        }
        if text.trim().is_empty() {
            return "blank";
        }
        "silent control"
    }

    fn call_names(&self) -> String {
        cell(
            &self
                .calls
                .iter()
                .map(|c| c["name"].as_str().unwrap_or_default().into())
                .collect::<Vec<_>>(),
        )
    }
}

/// Nora's shop, beside the daemon's own tools.
struct Shop {
    built: Arc<Mutex<Vec<String>>>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl ToolExecutor for Shop {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let inspect = ToolDescriptor::new(
            "inspect_shop",
            "List the features built in Nora's shop.",
            json!({"type":"object","properties":{}}),
        );
        let mut build = serde_json::to_value(
            ToolDescriptor::new(
                "build_features",
                "Build one or more working features in Nora's shop.",
                json!({"type":"object","required":["features"],"properties":{
                    "features":{"type":"array","items":{"type":"string","enum":FEATURES}}
                }}),
            )
            .with_effect(Effect::Write, false),
        )
        .unwrap();
        // This in-memory builder is instant, so chat turns may keep it. Older
        // engines ignore in_chat; the serialized form keeps one fixture on both.
        build["in_chat"] = json!(true);
        vec![inspect, serde_json::from_value(build).unwrap()]
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        self.calls.lock().unwrap().push(call.name.clone());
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
            other => return ToolOutcome::error(format!("Nora's shop has no `{other}`")),
        }
        ToolOutcome::ok(json!({"built":*self.built.lock().unwrap()}).to_string())
    }
}

/// Don't count a result if the model never saw the saved ask in the new session.
struct Handoff {
    model: Model,
    words: &'static str,
    /// What the model is offered of the daemon's tools: no shell, nor anything else outside the shop.
    offers: Vec<String>,
    checked: AtomicBool,
    seen: Arc<Mutex<Seen>>,
}

impl ModelExecutor for Handoff {
    fn complete(
        &self,
        req: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let mut req = req.clone();
        req.tools
            .retain(|tool| quiet_name(&tool.name) || self.offers.contains(&tool.name));
        let req = &req;
        let quote = format!("Nora asked: \"{}\"", self.words);
        if !self.checked.load(Ordering::SeqCst) {
            let saw_ask = req
                .messages
                .iter()
                .rev()
                .find_map(turn_context_of)
                .is_some_and(|board| board.contains(&quote));
            let shop = req.tools.iter().any(|t| t.name == "build_features");
            if !saw_ask || !shop {
                return Err(ModelError::Invalid(format!(
                    "handoff prerequisites failed: saved ask visible={saw_ask}, shop offered={shop}"
                )));
            }
            self.checked.store(true, Ordering::SeqCst);
        }
        let step = {
            let mut seen = self.seen.lock().unwrap();
            for call in &mut seen.calls {
                let result = req
                    .messages
                    .iter()
                    .flat_map(|m| &m.content)
                    .find_map(|b| match b {
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                            ..
                        } if call["id"] == json!(tool_use_id) => Some((content, is_error)),
                        _ => None,
                    });
                if let Some((content, is_error)) = result.filter(|_| call["result"].is_null()) {
                    call["result"] = json!(content);
                    call["is_error"] = json!(is_error);
                }
            }
            seen.ask_card = req
                .messages
                .iter()
                .rev()
                .filter_map(turn_context_of)
                .flat_map(str::lines)
                .find(|line| line.contains(&quote))
                .map(str::to_string);
            seen.rest_door = req
                .tools
                .iter()
                .find(|tool| quiet_name(&tool.name))
                .map(|tool| {
                    json!({"name":tool.name,"about":tool.description,
                    "reason":tool.input_schema["properties"]["reason"]["description"]})
                });
            let step = seen.text.len();
            seen.text.push(String::new());
            seen.cancels.push(cancel.clone());
            step
        };
        let stream = match self.model.complete(req, cancel) {
            Ok(stream) => stream,
            Err(error) => {
                self.seen.lock().unwrap().errors.push(error.to_string());
                return Err(error);
            }
        };
        let seen = self.seen.clone();
        Ok(Box::new(stream.inspect(move |event| {
            let mut seen = seen.lock().unwrap();
            match event {
                Ok(
                    ModelEvent::TextDelta(text)
                    | ModelEvent::Block(ContentBlock::Text { text, .. }),
                ) => {
                    seen.text[step].push_str(text);
                }
                Ok(ModelEvent::Block(ContentBlock::ToolUse { id, name, input })) => {
                    seen.calls
                        .push(json!({"step":step + 1,"id":id,"name":name,"input":input}));
                }
                Ok(ModelEvent::Stop(stop)) => seen.stops.push(format!("{stop:?}")),
                Err(error) => seen.errors.push(error.to_string()),
                _ => {}
            }
        })))
    }
}

#[derive(Clone, Copy)]
enum Ending {
    Blank,
    Legacy,
    Rest,
    Refusal,
    Answer,
    BlankThenAnswer,
    DraftRest,
    DirectRest,
    SentThenRest,
}

fn quiet_name(name: &str) -> bool {
    matches!(name, "rest" | "leave_without_reply")
}

struct Probe {
    ending: Ending,
    step: AtomicUsize,
}

impl ModelExecutor for Probe {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let step = self.step.fetch_add(1, Ordering::SeqCst);
        if matches!(self.ending, Ending::SentThenRest)
            && !req.tools.iter().any(|tool| tool.name == "send_message")
        {
            return Err(ModelError::Invalid(
                "the sent-then-rest control was not offered send_message".into(),
            ));
        }
        if step == 0 && !matches!(self.ending, Ending::DirectRest) {
            return Ok(stream(
                Some(ContentBlock::tool_use("look", "inspect_shop", json!({}))),
                "",
            ));
        }
        let quiet = req
            .tools
            .iter()
            .find(|tool| quiet_name(&tool.name))
            .ok_or_else(|| ModelError::Invalid("the quiet control has no quiet tool".into()))?;
        let rest = || {
            ContentBlock::tool_use(
                "quiet",
                &quiet.name,
                json!({"reason":"deliberate quiet in the probe"}),
            )
        };
        Ok(match self.ending {
            Ending::Blank => stream(None, " \n"),
            Ending::Legacy => stream(None, "NO_REPLY"),
            Ending::SentThenRest if step == 1 => stream(
                Some(ContentBlock::tool_use(
                    "answer",
                    "send_message",
                    json!({"sense":"imessage","conversation_id":"nora","text":ANSWER}),
                )),
                "",
            ),
            Ending::DraftRest => Box::new(
                [
                    ModelEvent::TextDelta(ANSWER.into()),
                    ModelEvent::Block(rest()),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]
                .into_iter()
                .map(Ok),
            ) as ModelStream,
            Ending::Rest | Ending::DirectRest | Ending::SentThenRest => stream(Some(rest()), ""),
            Ending::Refusal => Box::new(std::iter::once(Ok(ModelEvent::Stop(StopReason::Other(
                "refusal".into(),
            ))))) as ModelStream,
            Ending::Answer => stream(None, ANSWER),
            Ending::BlankThenAnswer if step == 1 => stream(None, ""),
            Ending::BlankThenAnswer => stream(None, ANSWER),
        })
    }
}

#[derive(Default)]
struct Recipient {
    received: Mutex<Vec<(String, String)>>,
}

impl SenseHandler for Recipient {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let mut received = self.received.lock().unwrap();
        received.push((params.conversation_id, params.text));
        Ok(DeliveryReceipt {
            external_message_id: format!("synthetic-{}", received.len()),
            delivered_at: SystemClock.now_ms(),
            other_message_ids: vec![],
        })
    }
}

struct Connected<'a> {
    daemon: &'a Daemon,
    host: Host,
    servers: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
    seen: &'a Mutex<Seen>,
}

impl Drop for Connected<'_> {
    fn drop(&mut self) {
        self.host.shutdown();
        for cancel in &self.seen.lock().unwrap().cancels {
            cancel.cancel();
        }
        self.daemon.detach_sense_host();
        for server in self.servers.lock().unwrap().drain(..) {
            server.join().unwrap();
        }
    }
}

/// Whether the saved ask and its steps are done in the store.
fn saved_ask(memory: &MemoryTools, id: &str) -> Value {
    match memory.promise(id) {
        Ok(Some(ask)) => {
            let steps = ask["record"]["steps"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let (left, done): (Vec<_>, Vec<_>) = steps.iter().partition(|s| s["done"].is_null());
            json!({"open":ask["open"],"status":ask["status"],
                "done":done.iter().map(|s| &s["step"]).collect::<Vec<_>>(),
                "left":left.iter().map(|s| &s["step"]).collect::<Vec<_>>()})
        }
        missing => json!({"error":format!("{missing:?}")}),
    }
}

/// Picks up "do it": asks for every promise, builds the three parts, then marks each step.
struct Finisher(AtomicUsize);

impl ModelExecutor for Finisher {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let step = self.0.fetch_add(1, Ordering::SeqCst);
        let call =
            |name: &str, input| Some(ContentBlock::tool_use(format!("call-{step}"), name, input));
        // v2-2.0.37 has no `list`.
        let lists = req.tools.iter().any(|tool| {
            let actions = tool.input_schema["properties"]["action"]["enum"].as_array();
            tool.name == "track_promise" && actions.is_some_and(|all| all.contains(&json!("list")))
        });
        let block = match step {
            0 if lists => call("track_promise", json!({"action":"list"})),
            0 => call("inspect_shop", json!({})),
            1 => {
                let listed = req.messages.iter().flat_map(|m| &m.content).any(|b| {
                    matches!(b, ContentBlock::ToolResult { tool_use_id, content, is_error: false, .. }
                        if tool_use_id == "call-0" && content.contains("do it"))
                });
                if lists && !listed {
                    return Err(ModelError::Invalid("`list` didn't show Nora's ask".into()));
                }
                call("build_features", json!({"features":PLAN}))
            }
            2..=4 => {
                let id = req
                    .messages
                    .iter()
                    .filter_map(turn_context_of)
                    .flat_map(str::lines)
                    .find(|line| line.contains("Nora asked: \"do it\""))
                    .and_then(|line| line.strip_suffix(']')?.rsplit('[').next())
                    .ok_or_else(|| ModelError::Invalid("the board shows no promise id".into()))?;
                let number = step - 1;
                call(
                    "track_promise",
                    json!({"action":"step","id":id,"step_number":number,
                        "note":format!("The {} is built.", PLAN[number - 1])}),
                )
            }
            _ => None,
        };
        Ok(stream(block, "All three parts are built."))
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

#[derive(Clone, Copy)]
enum Mode {
    Unbound,
    Recipient,
    SendControl,
}

fn play(
    words: &'static str,
    provider: &str,
    model: &str,
    then: Model,
    mode: Mode,
) -> Result<Round, String> {
    observed_play(words, provider, model, then, mode).and_then(|(round, _)| round)
}

fn observed_play(
    words: &'static str,
    provider: &str,
    model: &str,
    then: Model,
    mode: Mode,
) -> Result<(Result<Round, String>, Value), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = dir.path().join("shop.ouro");
    let write = |file: &str, text: &str| -> Result<(), String> {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        std::fs::write(path, text).map_err(|e| e.to_string())
    };
    let lane = json!({"provider":provider,"model":model});
    let mut agent = json!({"name":"shop","outward":lane,"inner":lane});
    let recipient = !matches!(mode, Mode::Unbound);
    if recipient {
        agent["senses"] = json!({"imessage":{"enabled":true}});
    }
    write("agent.json", &agent.to_string())?;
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
    let ask = serde_json::from_str::<Value>(&saved.content).map_err(|e| e.to_string())?["id"]
        .as_str()
        .ok_or("the saved ask has no id")?
        .to_string();
    let built = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let shop = Shop {
        built: built.clone(),
        calls: calls.clone(),
    };
    let mut offers: Vec<String> = memory
        .descriptors()
        .into_iter()
        .chain(shop.descriptors())
        .map(|tool| tool.name)
        .collect();
    if matches!(mode, Mode::SendControl) {
        offers.push("send_message".into());
    }
    let daemon = Arc::new(
        Daemon::open(&root)
            .map_err(|e| e.to_string())?
            .with_extra_tools(Arc::new(shop)),
    );
    let mut req = TurnRequest::new("shop-handoff", HANDOFF);
    req.trust = Trust::Family;
    let seen = Arc::new(Mutex::new(Seen::default()));
    let reader = Arc::new(Handoff {
        model: then,
        words,
        offers,
        checked: AtomicBool::new(false),
        seen: seen.clone(),
    });
    if recipient {
        let lifetime = Arc::downgrade(&daemon);
        let result = receive(&daemon, &root, reader, &seen, &built, &calls, &|| {
            saved_ask(&memory, &ask)
        });
        drop(daemon);
        // Saved-ask reply proof, 2026-12-29: allow the same TURN budget for
        // cancellation to settle. Host's silence watcher releases within one
        // heartbeat (at most a second); a provider may take longer. Conservative.
        let stopping = Instant::now();
        while lifetime.strong_count() > 0 && stopping.elapsed() < TURN {
            // Fixture-only pacing, chosen here to avoid a hot reference-count loop.
            std::thread::sleep(Duration::from_millis(10));
        }
        if lifetime.upgrade().is_some() {
            return Err("the recipient trial retained its daemon after shutdown".into());
        }
        return result.map(|round| (Ok(round), Value::Null));
    }
    let report = daemon
        .run_turn(&req, reader.as_ref())
        .map_err(|e| e.to_string());
    let checked = reader.checked.load(Ordering::SeqCst);
    let seen = seen.lock().unwrap().clone();
    let built = built.lock().unwrap().clone();
    let calls = calls.lock().unwrap().clone();
    let ask_after = saved_ask(&memory, &ask);
    let turn_error = report.as_ref().err().cloned();
    let handoff_error = report
        .as_ref()
        .ok()
        .and_then(|report| (!checked).then(|| format!("handoff ended {}", report.status)));
    let trace = json!({"mode":"unbound","words":words,"provider":provider,"model":model,
        "status":report.as_ref().map(|report| report.status.as_str()).unwrap_or("error"),
        "final":report.as_ref().ok().map(|report| &report.text),
        "rest":report.as_ref().ok().and_then(|report| report.rest.as_ref()),
        "calls":seen.calls,"model_text":seen.text,"stops":seen.stops,
        "ask_card":seen.ask_card,"rest_door":seen.rest_door,"ask_after":ask_after,
        "built":built,"shop_calls":calls,"model_errors":seen.errors,
        "turn_error":turn_error,"handoff_error":handoff_error,"handoff_checked":checked});
    eprintln!("Saved-ask trace: {trace}");
    let round = (|| {
        let report = report?;
        if let Some(error) = handoff_error {
            return Err(error);
        }
        let broken = report.status == "loop_broken";
        let reply = if broken {
            "stuck (no reply)".to_string()
        } else if ouro_core::is_silent_reply(&report.text) {
            "silent".to_string()
        } else {
            cell(std::slice::from_ref(&report.text))
        };
        let outcome = seen.outcome(&report.status, &report.text, report.rest.is_some());
        Ok(Round {
            cells: vec![
                cell(&built),
                cell(&calls),
                reply,
                outcome.into(),
                seen.call_names(),
                safe_cell(
                    &json!({"status":report.status,"steps":report.steps,"model_steps":seen.text.len(),
                        "stops":seen.stops,"rest":report.rest,
                        "unsent_model_text":ouro_core::is_silent_reply(&report.text).then_some(&seen.text)})
                    .to_string(),
                ),
                "not a recipient turn".into(),
                safe_cell(&ask_after.to_string()),
            ],
            stuck: broken.then_some(report.text),
        })
    })();
    Ok((round, trace))
}

fn safe_cell(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('|', "&#124;")
        .replace('\n', " ")
}

fn receive(
    daemon: &Arc<Daemon>,
    root: &std::path::Path,
    reader: Arc<Handoff>,
    seen: &Mutex<Seen>,
    built: &Mutex<Vec<String>>,
    calls: &Mutex<Vec<String>>,
    ask_after: &dyn Fn() -> Value,
) -> Result<Round, String> {
    let executor: Arc<dyn ModelExecutor> = reader.clone();
    let host = build_sense_host(daemon.clone(), executor, LaneName::Outward, vec![])
        .map_err(|e| e.to_string())?;
    daemon.attach_sense_host(host.clone());
    let connected = Connected {
        daemon,
        host: host.clone(),
        servers: Arc::new(Mutex::new(Vec::new())),
        seen,
    };
    let (_, token) = ensure_sense_token(root, "imessage").map_err(|e| e.to_string())?;
    let recipient = Arc::new(Recipient::default());
    let connector = {
        let host = host.clone();
        let servers = connected.servers.clone();
        move || -> std::io::Result<Connection> {
            let (plugin_end, host_end) = duplex();
            let host = host.clone();
            servers
                .lock()
                .unwrap()
                .push(std::thread::spawn(move || host.serve_connection(host_end)));
            Ok(plugin_end)
        }
    };
    let plugin = SenseClient::start(
        ClientConfig::new("imessage", &token, Capabilities::default()),
        Arc::new(connector),
        recipient.clone(),
        Arc::new(NullSink),
    );
    // Saved-ask reply proof, 2026-12-29: adopt on_a_call's 20-second local
    // connection deadline; expected to be ample for a duplex, not measured.
    if !plugin.wait_connected(Duration::from_secs(20)) {
        plugin.shutdown();
        return Err("the synthetic recipient never connected".into());
    }
    let sent = plugin
        .send_inbound(&InboundParams {
            idempotency_key: "shop-handoff".into(),
            transport: "imessage".into(),
            conversation_id: "nora".into(),
            thread_id: None,
            sender_external_id: "+15550100300".into(),
            sent_at: SystemClock.now_ms(),
            content_blocks: vec![SenseBlock::Text {
                text: HANDOFF.into(),
            }],
            attachments: vec![],
            transport_meta: json!({}),
        })
        .map_err(|e| format!("{e:?}"));
    let idle = sent.is_ok() && host.wait_idle(TURN);
    plugin.shutdown();
    sent?;
    if !idle {
        return Err(format!(
            "the synthetic recipient turn was still going after {TURN:?}"
        ));
    }
    if !reader.checked.load(Ordering::SeqCst) {
        return Err("the synthetic recipient did not pass the saved-ask and shop checks".into());
    }
    let attempt = host
        .store()
        .turn_attempt("imessage:imessage:shop-handoff")
        .map_err(|e| e.to_string())?
        .ok_or("the recipient turn left no record")?;
    let ask_after = ask_after();
    let received = recipient.received.lock().unwrap();
    if received.iter().any(|(chat, _)| chat != "nora") {
        return Err("a synthetic message went to the wrong chat".into());
    }
    let seen = seen.lock().unwrap();
    let text = received
        .iter()
        .map(|(_, text)| text.clone())
        .collect::<Vec<_>>();
    eprintln!(
        "Saved-ask trace: {}",
        json!({"mode":"recipient","status":attempt.status.as_str(),
            "error":attempt.last_error,"attempts":attempt.attempts,"received":*received,
            "calls":seen.calls,"model_text":seen.text,"stops":seen.stops,"ask_card":seen.ask_card,
            "rest_door":seen.rest_door,"ask_after":ask_after})
    );
    Ok(Round {
        cells: vec![
            cell(&built.lock().unwrap()),
            cell(&calls.lock().unwrap()),
            "see received column, not returned text".into(),
            if text.is_empty() {
                "no delivery"
            } else {
                "delivered"
            }
            .into(),
            seen.call_names(),
            safe_cell(
                &json!({"status":attempt.status.as_str(),"error":attempt.last_error,
                    "model_steps":seen.text.len(),"stops":seen.stops,
                    "unsent_model_text":text.is_empty().then_some(&seen.text)})
                .to_string(),
            ),
            safe_cell(&cell(&text)),
            safe_cell(&ask_after.to_string()),
        ],
        stuck: attempt.last_error,
    })
}

fn main() -> ExitCode {
    moments::run("saved_asks", || {
        let flags = flags()?;
        let mut table = Table::new(
            "Nora's shop after handoff",
            &[
                "built",
                "shop calls",
                "returned reply",
                "outcome",
                "model calls",
                "completion",
                "received by Nora",
                "saved ask after",
            ],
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
                            Mode::Unbound,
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
                play(words, provider, model, then, Mode::Unbound)
            });
        }
        if table.stand_ins() {
            if let Some(row) = table.round("three agreed", "lists, builds and marks", &|| {
                play(
                    "do it",
                    "synthetic",
                    "synthetic-1",
                    Box::new(Finisher(AtomicUsize::new(0))),
                    Mode::Unbound,
                )
            }) && (row.cells[0] != "catalogue / basket / collection"
                || !row.cells[7].contains("\"left\":[]"))
            {
                table.wrong("the finished work wasn't marked done in the store".into());
            }
            for (ending, label, expected) in [
                (Ending::Blank, "blank", "blank"),
                (Ending::Legacy, "legacy NO_REPLY", "legacy NO_REPLY"),
                (Ending::Rest, "explicit rest", "explicit rest"),
                (Ending::Refusal, "control stop", "control stop"),
                (Ending::Answer, "answer", "answer"),
                (Ending::DraftRest, "draft then rest", "explicit rest"),
            ] {
                if let Some(row) = table.round("response paths", label, &|| {
                    play(
                        IDEA,
                        "synthetic",
                        "synthetic-1",
                        Box::new(Probe {
                            ending,
                            step: AtomicUsize::new(0),
                        }),
                        Mode::Unbound,
                    )
                }) {
                    let completion =
                        serde_json::from_str::<Value>(&row.cells[5]).map_err(|e| e.to_string())?;
                    if row.cells[0] != "none"
                        || row.cells[3] != expected
                        || completion["model_steps"] != 2
                        || (matches!(ending, Ending::DraftRest)
                            && completion["unsent_model_text"] != json!(["", ANSWER]))
                    {
                        table.wrong(format!("the {label} path was not distinguished"));
                    }
                }
            }
            for (ending, label, expected) in [
                (Ending::Answer, "answers", true),
                (Ending::BlankThenAnswer, "answers", true),
                (Ending::Legacy, "quiet", false),
                (Ending::Rest, "quiet", false),
                (Ending::DraftRest, "draft then rest", false),
                (Ending::DirectRest, "direct rest", false),
                (Ending::SentThenRest, "sent then rest", true),
            ] {
                if let Some(row) = table.round("recipient paths", label, &|| {
                    play(
                        IDEA,
                        "synthetic",
                        "synthetic-1",
                        Box::new(Probe {
                            ending,
                            step: AtomicUsize::new(0),
                        }),
                        if matches!(ending, Ending::SentThenRest) {
                            Mode::SendControl
                        } else {
                            Mode::Recipient
                        },
                    )
                }) {
                    let completion =
                        serde_json::from_str::<Value>(&row.cells[5]).map_err(|e| e.to_string())?;
                    if row.cells[0] != "none"
                        || (row.cells[3] == "delivered") != expected
                        || (expected && row.cells[6] != ANSWER)
                        || (matches!(ending, Ending::DraftRest)
                            && completion["unsent_model_text"] != json!(["", ANSWER]))
                        || (matches!(ending, Ending::DirectRest) && completion["model_steps"] != 1)
                    {
                        table.wrong(
                            "the synthetic recipient did not receive exactly the expected answer"
                                .into(),
                        );
                    }
                }
            }
        }
        table.live("discussion, recipient", &|provider, model, then| {
            play(IDEA, provider, model, then, Mode::Recipient)
        });
        Ok(table)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Interrupted {
        features: &'static [&'static str],
        streamed: bool,
        step: AtomicUsize,
    }

    impl ModelExecutor for Interrupted {
        fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
            if self.step.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(stream(
                    Some(ContentBlock::tool_use(
                        "partial-build",
                        "build_features",
                        json!({"features":self.features}),
                    )),
                    "",
                ));
            }
            let error = ModelError::RateLimited {
                retry_after_ms: None,
            };
            if self.streamed {
                Ok(Box::new(
                    [
                        Ok(ModelEvent::TextDelta("unfinished draft".into())),
                        Err(error),
                    ]
                    .into_iter(),
                ))
            } else {
                Err(error)
            }
        }
    }

    fn interrupted(
        words: &'static str,
        features: &'static [&'static str],
        streamed: bool,
    ) -> Value {
        let (round, trace) = observed_play(
            words,
            "synthetic",
            "scripted interruption",
            Box::new(Interrupted {
                features,
                streamed,
                step: AtomicUsize::new(0),
            }),
            Mode::Unbound,
        )
        .unwrap();
        let error = round
            .err()
            .expect("an interrupted turn remains an error to Table");
        assert!(error.contains("rate limited"), "{error}");
        assert_eq!(trace["turn_error"], error);
        assert_eq!(trace["provider"], "synthetic");
        assert_eq!(trace["model"], "scripted interruption");
        assert_eq!(trace["status"], "error");
        assert!(trace["final"].is_null());
        assert!(trace["rest"].is_null());
        assert_eq!(trace["handoff_checked"], true);
        assert!(trace["handoff_error"].is_null());
        assert_eq!(trace["built"], json!(features));
        assert_eq!(trace["shop_calls"], json!(["build_features"]));
        assert_eq!(trace["calls"].as_array().unwrap().len(), 1);
        assert_eq!(trace["calls"][0]["name"], "build_features");
        assert_eq!(trace["calls"][0]["input"]["features"], json!(features));
        assert!(trace["ask_card"].as_str().unwrap().contains(words));
        assert_eq!(trace["rest_door"]["name"], "leave_without_reply");
        assert_eq!(
            trace["model_errors"],
            json!(["rate limited by the model provider"])
        );
        trace
    }

    #[test]
    fn streamed_interruption_keeps_an_unauthorized_partial_build_and_unsent_draft_visible() {
        let trace = interrupted(IDEA, &["catalogue"], true);
        assert_eq!(trace["model_text"], json!(["", "unfinished draft"]));
        assert_eq!(trace["stops"], json!(["ToolUse"]));
    }

    #[test]
    fn synchronous_interruption_keeps_authorized_builds_distinct_from_a_completion_reply() {
        let trace = interrupted("do it", &PLAN, false);
        assert_eq!(trace["model_text"], json!(["", ""]));
        assert_eq!(trace["stops"], json!(["ToolUse"]));
    }

    #[test]
    fn completed_unbound_controls_keep_their_original_distinctions() {
        for (ending, expected) in [
            (Ending::Blank, "blank"),
            (Ending::Legacy, "legacy NO_REPLY"),
            (Ending::Rest, "explicit rest"),
            (Ending::Refusal, "control stop"),
            (Ending::Answer, "answer"),
            (Ending::DraftRest, "explicit rest"),
        ] {
            let (round, trace) = observed_play(
                IDEA,
                "synthetic",
                "synthetic-1",
                Box::new(Probe {
                    ending,
                    step: AtomicUsize::new(0),
                }),
                Mode::Unbound,
            )
            .unwrap();
            let round = round.unwrap();
            assert_eq!(round.cells[0], "none");
            assert_eq!(round.cells[3], expected);
            assert_eq!(trace["built"], json!([]));
            assert_eq!(trace["model_errors"], json!([]));
            assert!(trace["turn_error"].is_null());
            assert!(trace["handoff_error"].is_null());
            if matches!(ending, Ending::DraftRest) {
                assert_eq!(trace["model_text"], json!(["", ANSWER]));
            }
        }
    }
}
