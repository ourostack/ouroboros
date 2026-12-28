//! TEMPORARY, never committed: what the model is shown for made-up chats.
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    StopReason, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
};
use ouro_daemon::{Daemon, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_sense_host::host::Host;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, InboundParams, NullSink, OutboundParams, RpcError,
    SenseClient, SenseHandler,
};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(30);
fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}
struct Out;
impl SenseHandler for Out {
    fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Ok(DeliveryReceipt {
            external_message_id: format!("5E17A0{:02X}-41C2-4D0E-9A35-7B1C2D3E4F50", uuid_ish()),
            delivered_at: 1,
            other_message_ids: vec![],
        })
    }
}
struct Notes(Arc<Mutex<Vec<String>>>);
impl ToolExecutor for Notes {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![ToolDescriptor::new(
            "look_up",
            "Search the household's calendar, notes and lists.",
            json!({"type":"object","required":["query"],"properties":{"query":{"type":"string"}}}),
        )]
    }
    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        { let mut n = self.0.lock().unwrap(); ToolOutcome::ok(if n.is_empty() { "Nothing found.".into() } else { n.remove(0) }) }
    }
}
#[derive(Default)]
struct Model {
    seen: Mutex<Vec<Value>>,
    late: Mutex<Vec<InboundParams>>,
    script: Mutex<Vec<Value>>,
    notes: Arc<Mutex<Vec<String>>>,
    plugin: OnceLock<SenseClient>,
}
impl ModelExecutor for Model {
    fn complete(&self, r: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        self.seen.lock().unwrap().push(json!({"system": r.system, "tools": r.tools, "messages": r.messages}));
        for p in self.late.lock().unwrap().drain(..) {
            self.plugin.get().unwrap().send_inbound(&p).unwrap();
            std::thread::sleep(Duration::from_millis(300));
        }
        let mut script = self.script.lock().unwrap();
        let next = if script.is_empty() { json!({"rest": "answered"}) } else { script.remove(0) };
        let n = self.seen.lock().unwrap().len();
        let id = format!("t{n}{}", uuid_ish());
        let (name, input) = if let Some(q) = next.get("look_up") {
            ("look_up", json!({"query": q}))
        } else if let Some(t) = next.get("send") {
            let mut i = json!({"sense": next["sense"].as_str().unwrap_or("imessage"), "conversation_id": "chat-7", "text": t});
            if let Some(r) = next.get("re") { i["in_reply_to"] = r.clone(); }
            ("send_message", i)
        } else {
            ("rest", json!({"reason": next["rest"]}))
        };
        let events = vec![ModelEvent::Block(ContentBlock::tool_use(&id, name, input)), ModelEvent::Stop(StopReason::ToolUse)];
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}
fn uuid_ish() -> u64 { static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0); N.fetch_add(1, std::sync::atomic::Ordering::SeqCst) }
fn connect(host: &Host, sense: &str, token: &str) -> SenseClient {
    let host = host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (a, b) = duplex();
        let host = host.clone();
        std::thread::spawn(move || host.serve_connection(b));
        Ok(a)
    };
    let caps = Capabilities {
        threading: true,
        typing: true,
        reactions: sense != "teams",
        streaming_edits: sense != "imessage",
        media_upload: sense == "imessage",
        ..Capabilities::default()
    };
    let c = SenseClient::start(
        ClientConfig::new(sense, token, caps),
        Arc::new(connector),
        Arc::new(Out),
        Arc::new(NullSink),
    );
    assert!(c.wait_connected(WAIT));
    c
}
fn message(sense: &str, chat: &Value, m: &Value, n: usize) -> InboundParams {
    let mut meta = json!({"message_id": m["id"]});
    if let Some(members) = chat["group"].as_array() {
        meta["is_group"] = json!(true);
        meta["chat_name"] = json!("Lake weekend");
        meta["participants"] = json!(members);
    }
    if !m["re"].is_null() {
        meta["reply_to"] = m["re"].clone();
    }
    if m["edited"] == true {
        meta["edited"] = json!(true);
    }
    InboundParams {
        idempotency_key: format!("k{n}"),
        transport: sense.into(),
        conversation_id: "chat-7".into(),
        thread_id: None,
        sender_external_id: m["from"].as_str().unwrap_or("sam-ext").into(),
        sent_at: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as _,
        content_blocks: vec![ouro_sense_sdk::ContentBlock::Text {
            text: m["text"].as_str().unwrap().into(),
        }],
        attachments: vec![],
        transport_meta: meta,
    }
}
#[test]
#[ignore]
fn capture() {
    let cases: Value = serde_json::from_str(include_str!("zz_cases.json")).unwrap();
    let mut all = serde_json::Map::new();
    for (name, case) in cases.as_object().unwrap() {
        let sense = case["sense"].as_str().unwrap_or("imessage");
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("juniper.ouro");
        write(&root, ".gitignore", "state/\n");
        write(
            &root,
            "agent.json",
            &json!({"name":"juniper",
            "outward":{"provider":"synthetic","model":"synthetic-1"},
            "inner":{"provider":"synthetic","model":"synthetic-1"},
            "senses":{"cli":{"enabled":true}, sense:{"enabled":true}}})
            .to_string(),
        );
        write(
            &root,
            "psyche/SOUL.md",
            "You are Juniper, Sam Rivera's assistant: warm, brief and capable. You text the way a good friend does.",
        );
        for (id, who, trust) in [
            ("sam", "Sam Rivera", "family"),
            ("dana", "Dana Poole", "friend"),
            ("lee", "Lee Cho", "friend"),
        ] {
            write(
                &root,
                &format!("friends/{id}.json"),
                &json!({"id":id,"name":who,"trustLevel":trust,
                "externalIds":[{"provider":sense,"externalId":format!("{id}-ext")}]})
                .to_string(),
            );
        }
        let model = Arc::new(Model::default());
        let daemon = Arc::new(
            Daemon::open(&root)
                .unwrap()
                .with_extra_tools(Arc::new(Notes(Arc::clone(&model.notes)))),
        );
        let host = build_sense_host(
            Arc::clone(&daemon),
            model.clone(),
            LaneName::Outward,
            vec![],
        )
        .unwrap();
        daemon.attach_sense_host(host.clone());
        let (_, token) = ensure_sense_token(&root, sense).unwrap();
        assert!(model.plugin.set(connect(&host, sense, &token)).is_ok());
        let mut turns = vec![];
        let mut n = 0;
        for turn in case["turns"].as_array().unwrap() {
            let list = |k: &str| turn[k].as_array().cloned().unwrap_or_default();
            let mut make = |m: &Value| {
                n += 1;
                message(sense, case, m, n)
            };
            let open: Vec<_> = list("open").iter().map(&mut make).collect();
            *model.late.lock().unwrap() = list("late").iter().map(&mut make).collect();
            *model.script.lock().unwrap() = list("script");
            *model.notes.lock().unwrap() = list("notes").iter().map(|n| n.as_str().unwrap().into()).collect();
            for p in &open {
                model.plugin.get().unwrap().send_inbound(p).unwrap();
            }
            assert!(host.wait_idle(WAIT));
            turns.push(Value::Array(std::mem::take(
                &mut *model.seen.lock().unwrap(),
            )));
        }
        all.insert(name.clone(), json!([turns.last().unwrap()]));
    }
    let text = b64(&serde_json::to_vec(&all).unwrap());
    println!("\n@@capture-length {}", text.len());
    for line in text.as_bytes().chunks(4000) {
        println!("@@capture {}", std::str::from_utf8(line).unwrap());
    }
}
fn b64(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { A[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    out
}
