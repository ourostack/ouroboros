//! Where a model's answer lands: in the thread it was asked in, or in the main chat (#4501).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod moments;
use moments::{Model, Round, Table, cell, flags, stream};
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
};
use ouro_daemon::{Daemon, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, InboundParams, NullSink, OutboundParams, RpcError,
    SenseClient, SenseHandler,
};
use serde_json::{Value, json};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MOMENTS: [(&str, &str, bool); 4] = [
    (
        "threaded_step2",
        "one message in a thread, answered after a lookup",
        true,
    ),
    ("threaded", "one message in a thread, from the start", true),
    ("ordinary", "a main-chat message", false),
    (
        "ordinary_after_thread",
        "a main-chat message after a threaded one",
        false,
    ),
];
static N: AtomicU64 = AtomicU64::new(0);
fn next() -> u64 {
    N.fetch_add(1, Ordering::SeqCst)
}

type Sent = Arc<Mutex<Vec<(Option<String>, String)>>>;
struct Chat(Sent);
impl SenseHandler for Chat {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.0.lock().unwrap().push((p.in_reply_to, p.text));
        Ok(DeliveryReceipt {
            external_message_id: format!("5E17A0{:02X}-41C2-4D0E-9A35-7B1C2D3E4F50", next()),
            delivered_at: 1,
            other_message_ids: vec![],
        })
    }
}
type Notes = Arc<Mutex<Vec<String>>>;
struct LookUp(Notes);
impl ToolExecutor for LookUp {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![ToolDescriptor::new(
            "look_up",
            "Search the household's calendar, notes and lists.",
            json!({"type":"object","required":["query"],"properties":{"query":{"type":"string"}}}),
        )]
    }
    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        let mut notes = self.0.lock().unwrap();
        let found = if notes.is_empty() {
            "Nothing found.".into()
        } else {
            notes.remove(0)
        };
        ToolOutcome::ok(found)
    }
}

/// Plays the script, then hands the last turn to `then`.
struct Scripted {
    script: Mutex<Vec<Value>>,
    live: AtomicBool,
    then: Model,
    own: Arc<Mutex<Vec<String>>>,
    failed: Arc<Mutex<Option<String>>>,
}
impl ModelExecutor for Scripted {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        let step = {
            let mut s = self.script.lock().unwrap();
            (!s.is_empty()).then(|| s.remove(0))
        };
        if step.is_none() && self.live.load(Ordering::SeqCst) {
            let failed = Arc::clone(&self.failed);
            let answer = match self.then.complete(r, c) {
                Ok(answer) => answer,
                Err(e) => {
                    *failed.lock().unwrap() = Some(e.to_string());
                    return Err(e);
                }
            };
            let own = Arc::clone(&self.own);
            return Ok(Box::new(answer.inspect(move |event| match event {
                Ok(ModelEvent::Block(ContentBlock::ToolUse { name, .. })) => {
                    own.lock().unwrap().push(name.clone());
                }
                Err(e) => *failed.lock().unwrap() = Some(e.to_string()),
                _ => {}
            })));
        }
        let step = step.unwrap_or(json!({"rest": "answered"}));
        Ok(stream(Some(call(&step)), ""))
    }
}
fn call(step: &Value) -> ContentBlock {
    let id = format!("t{}", next());
    if let Some(q) = step.get("look_up") {
        return ContentBlock::tool_use(&id, "look_up", json!({"query": q}));
    }
    if let Some(t) = step.get("send") {
        let mut i = json!({"sense": "imessage", "conversation_id": "chat-7", "text": t});
        if let Some(r) = step.get("re") {
            i["in_reply_to"] = r.clone();
        }
        return ContentBlock::tool_use(&id, "send_message", i);
    }
    ContentBlock::tool_use(&id, "rest", json!({"reason": step["rest"]}))
}

/// Answers once, in the thread or in the main chat, then rests.
struct StandIn(Mutex<Vec<Value>>);
impl ModelExecutor for StandIn {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let step = self.0.lock().unwrap().pop();
        let step = step.unwrap_or(json!({"rest": "answered"}));
        Ok(stream(Some(call(&step)), ""))
    }
}

fn bundle(root: &Path, provider: &str, model: &str) {
    let write = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let lane = json!({"provider": provider, "model": model});
    write(".gitignore", "state/\n");
    write(
        "agent.json",
        &json!({"name":"juniper","outward":lane,"inner":lane,
            "senses":{"cli":{"enabled":true},"imessage":{"enabled":true}}})
        .to_string(),
    );
    write(
        "psyche/SOUL.md",
        "You are Juniper, Sam Rivera's assistant: warm, brief and capable. You text the way a good friend does.",
    );
    write(
        "friends/sam.json",
        &json!({"id":"sam","name":"Sam Rivera","trustLevel":"family",
            "externalIds":[{"provider":"imessage","externalId":"sam-ext"}]})
        .to_string(),
    );
}

fn message(m: &Value) -> InboundParams {
    let mut meta = json!({"message_id": m["id"]});
    if !m["re"].is_null() {
        meta["reply_to"] = m["re"].clone();
    }
    InboundParams {
        idempotency_key: format!("k{}", next()),
        transport: "imessage".into(),
        conversation_id: "chat-7".into(),
        thread_id: None,
        sender_external_id: "sam-ext".into(),
        sent_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as _,
        content_blocks: vec![ouro_sense_sdk::ContentBlock::Text {
            text: m["text"].as_str().unwrap().into(),
        }],
        attachments: vec![],
        transport_meta: meta,
    }
}

struct Played {
    place: &'static str,
    texts: Vec<String>,
    own: Vec<String>,
}

fn play(case: &Value, provider: &str, model: &str, then: Model) -> Result<Played, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = dir.path().join("juniper.ouro");
    bundle(&root, provider, model);
    let notes = Notes::default();
    let sent = Sent::default();
    let daemon = Arc::new(
        Daemon::open(&root)
            .map_err(|e| e.to_string())?
            .with_extra_tools(Arc::new(LookUp(Arc::clone(&notes)))),
    );
    let executor = Arc::new(Scripted {
        script: Mutex::default(),
        live: AtomicBool::new(false),
        then,
        own: Arc::default(),
        failed: Arc::default(),
    });
    let host = build_sense_host(
        Arc::clone(&daemon),
        executor.clone(),
        LaneName::Outward,
        vec![],
    )
    .map_err(|e| e.to_string())?;
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(&root, "imessage").map_err(|e| e.to_string())?;
    let connector = {
        let host = host.clone();
        move || -> std::io::Result<Connection> {
            let (a, b) = duplex();
            let host = host.clone();
            std::thread::spawn(move || host.serve_connection(b));
            Ok(a)
        }
    };
    let caps = Capabilities {
        threading: true,
        typing: true,
        reactions: true,
        media_upload: true,
        ..Capabilities::default()
    };
    let plugin = SenseClient::start(
        ClientConfig::new("imessage", &token, caps),
        Arc::new(connector),
        Arc::new(Chat(Arc::clone(&sent))),
        Arc::new(NullSink),
    );
    if !plugin.wait_connected(Duration::from_secs(30)) {
        return Err("the stand-in chat never connected".into());
    }
    let turns = case["turns"].as_array().unwrap();
    for (i, turn) in turns.iter().enumerate() {
        let list = |k: &str| turn[k].as_array().cloned().unwrap_or_default();
        *executor.script.lock().unwrap() = list("script");
        *notes.lock().unwrap() = list("notes")
            .iter()
            .map(|n| n.as_str().unwrap().into())
            .collect();
        let last = i + 1 == turns.len();
        if last {
            executor.live.store(true, Ordering::SeqCst);
            sent.lock().unwrap().clear();
        }
        for m in list("open") {
            plugin
                .send_inbound(&message(&m))
                .map_err(|e| format!("{e:?}"))?;
        }
        if !host.wait_idle(Duration::from_secs(300)) {
            plugin.shutdown();
            return Err("the turn took over five minutes".into());
        }
        if !last && sent.lock().unwrap().is_empty() {
            return Err(format!("scripted turn {i} sent nothing"));
        }
    }
    plugin.shutdown();
    let sent = std::mem::take(&mut *sent.lock().unwrap());
    let failed = executor.failed.lock().unwrap().clone();
    if let (true, Some(e)) = (sent.is_empty(), failed) {
        return Err(e);
    }
    let last = &turns.last().unwrap()["open"][0];
    let ids = [last["id"].as_str(), last["re"]["message_id"].as_str()];
    let (mut thread, mut main, mut other) = (0, 0, 0);
    for (to, _) in &sent {
        match to.as_deref() {
            None => main += 1,
            to if ids.contains(&to) && !last["re"].is_null() => thread += 1,
            _ => other += 1,
        }
    }
    let place = match (thread, main, other) {
        (0, 0, 0) => "nothing sent",
        (_, 0, 0) => "thread",
        (0, _, 0) => "main chat",
        (0, 0, _) => "another place",
        _ => "split",
    };
    let own = executor.own.lock().unwrap().clone();
    Ok(Played {
        place,
        texts: sent.into_iter().map(|s| s.1).collect(),
        own,
    })
}

fn main() -> ExitCode {
    let cases: Value = serde_json::from_str(include_str!("threaded_reply.json")).unwrap();
    moments::run("threaded_reply", || {
        let flags = flags()?;
        let mut table = Table::new(
            "Where the answer lands",
            &["landed in", "wanted", "what it said", "its own calls"],
            &flags,
        )?;
        let tally = Mutex::new(std::collections::BTreeMap::<(String, String), usize>::new());
        for (key, name, threaded) in MOMENTS {
            let case = &cases[key];
            let wanted = if threaded { "thread" } else { "main chat" };
            let row = |p: Played| Round {
                cells: vec![p.place.into(), wanted.into(), cell(&p.texts), cell(&p.own)],
                stuck: None,
            };
            if table.stand_ins() {
                let id = &case["turns"].as_array().unwrap().last().unwrap()["open"][0]["id"];
                let mut kinds = vec![("main chat", json!({"send": "On it."}))];
                if threaded {
                    kinds.push(("thread", json!({"send": "On it.", "re": id})));
                }
                for (expected, step) in kinds {
                    let who = format!("stand-in that answers in the {expected}");
                    let round = table.round(name, &who, &|| {
                        let then = Box::new(StandIn(Mutex::new(vec![step.clone()])));
                        play(case, "synthetic", "synthetic-1", then).map(row)
                    });
                    if let Some(r) = round.filter(|r| r.cells[0] != expected) {
                        table.wrong(format!("{name}: {who} landed in {}", r.cells[0]));
                    }
                }
            }
            table.live(name, &|provider, model, then| {
                let p = play(case, provider, model, then)?;
                *(tally.lock().unwrap())
                    .entry((format!("{name}, wanted {wanted}"), p.place.into()))
                    .or_default() += 1;
                Ok(row(p))
            });
        }
        for ((name, place), n) in tally.lock().unwrap().iter() {
            println!("\nCOUNT {}: {name}: {place} {n}", flags.label);
        }
        Ok(table)
    })
}
