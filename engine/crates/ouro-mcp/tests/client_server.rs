use crate::common::{TestBackend, server};
use crate::patience::PATIENCE;
use ouro_core::{CancelToken, Effect, ToolCall, ToolContext, ToolExecutor, Trust};
use ouro_mcp::{
    ChangeKind, ChannelTransport, Client, ClientEvent, ClientHandler, ClientOptions,
    DefaultHandler, McpError, Root, RpcError, ToolSpec, serve_in_memory,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

fn connect(options: ClientOptions) -> (Arc<Client>, Arc<TestBackend>) {
    let backend = TestBackend::new();
    let srv = server(Arc::clone(&backend));
    let (transport, peer) = ChannelTransport::pair();
    serve_in_memory(&srv, peer);
    let client = Client::connect(Box::new(transport), Arc::new(DefaultHandler), options).unwrap();
    (Arc::new(client), backend)
}

fn ctx() -> ToolContext {
    ToolContext {
        bundle_id: "b".into(),
        session_id: "s".into(),
        trust: Trust::Family,
        approved: false,
        subagent_depth: 0,
        action_key: None,
        room_bytes: None,
    }
}

fn call(name: &str, input: Value) -> ToolCall {
    ToolCall {
        id: "1".into(),
        name: name.into(),
        input,
    }
}

#[test]
fn handshake_negotiates_and_reports_server() {
    let (client, _b) = connect(ClientOptions::default());
    assert_eq!(client.protocol_version(), "2025-11-25");
    assert_eq!(client.server_info()["name"], "test-server");
    assert_eq!(client.instructions().as_deref(), Some("be nice"));
    assert!(client.server_capabilities().get("tools").is_some());
    client.ping().unwrap();
}

#[test]
fn tools_list_and_call() {
    let (client, _b) = connect(ClientOptions::default());
    let names: Vec<_> = client
        .tools()
        .unwrap()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert!(names.contains(&"echo".to_string()));
    let ok = client.call_tool("echo", json!({"text": "hi"})).unwrap();
    assert_eq!(ok.text(), "hi");
    assert!(!ok.is_error);
    let bad = client.call_tool("fail", json!({})).unwrap();
    assert!(bad.is_error);
    let err = client.call_tool("nope", json!({})).unwrap_err();
    assert!(matches!(err, McpError::Rpc(_)));
}

#[test]
fn executor_maps_names_effects_and_errors() {
    let (client, _b) = connect(ClientOptions::default());
    let exec = McpToolExecutor::new().with_server("My Srv", Arc::clone(&client), true);
    let by_name =
        |d: &[ouro_core::ToolDescriptor], n: &str| d.iter().find(|t| t.name == n).cloned().unwrap();
    let d = exec.descriptors();
    assert_eq!(by_name(&d, "mcp__My_Srv__echo").effect, Effect::Read);
    assert_eq!(by_name(&d, "mcp__My_Srv__save").effect, Effect::Write);
    let wipe = by_name(&d, "mcp__My_Srv__wipe");
    assert_eq!(wipe.effect, Effect::Consequential);
    assert!(wipe.confirm);

    let untrusted = McpToolExecutor::new().with_server("s", client, false);
    let d = untrusted.descriptors();
    assert_eq!(by_name(&d, "mcp__s__echo").effect, Effect::Write);

    let out = exec.execute(&call("mcp__My_Srv__echo", json!({"text": "yo"})), &ctx());
    assert_eq!((out.content.as_str(), out.is_error), ("yo", false));
    let out = exec.execute(&call("mcp__My_Srv__echo", json!({})), &ctx());
    assert!(out.is_error && out.content.contains("text"));
    let out = exec.execute(&call("mcp__My_Srv__fail", json!({})), &ctx());
    assert!(out.is_error && out.content.contains("it broke"));
    assert!(exec.execute(&call("mcp__x__y", json!({})), &ctx()).is_error);
}

use ouro_mcp::McpToolExecutor;

#[test]
fn list_changed_marks_stale_and_refreshes() {
    let (client, backend) = connect(ClientOptions::default());
    let events = client.events();
    let before = client.tools().unwrap().len();
    backend.extra_tools.lock().unwrap().push(ToolSpec::new(
        "added",
        "new",
        json!({"type": "object"}),
    ));
    backend.change_tx.send(ChangeKind::Tools).unwrap();
    let event = events.recv_timeout(PATIENCE).unwrap();
    assert_eq!(event, ClientEvent::ToolsChanged);
    let after = client.tools().unwrap();
    assert_eq!(after.len(), before + 1);
    assert!(after.iter().any(|t| t.name == "added"));
}

#[test]
fn cancellation_sends_notification_and_stops_the_call() {
    let (client, _b) = connect(ClientOptions::default());
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        trigger.cancel();
    });
    let started = std::time::Instant::now();
    let err = client
        .call_tool_cancellable("slow", json!({}), &cancel)
        .unwrap_err();
    assert_eq!(err, McpError::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(3));
    client.ping().unwrap();
}

#[test]
fn a_call_that_shows_no_progress_times_out() {
    let options = ClientOptions {
        call_timeout: Duration::from_millis(150),
        ..ClientOptions::default()
    };
    let (client, _b) = connect(options);
    let err = client.call_tool("slow", json!({})).unwrap_err();
    assert!(matches!(err, McpError::Timeout { .. }), "{err:?}");
}

/// #5119, 2026-12-29: healthy progress gets ten seconds even on a busy test machine.
const CALL_LIMIT: Duration = Duration::from_secs(10);

/// Answers a server's question only after the call's limit.
struct SlowThinker;

impl ClientHandler for SlowThinker {
    fn supports_sampling(&self) -> bool {
        true
    }

    fn create_message(&self, _: &Value) -> Result<Value, ouro_mcp::RpcError> {
        std::thread::sleep(CALL_LIMIT + Duration::from_millis(500));
        Ok(json!({"role": "assistant"}))
    }
}

#[test]
fn a_call_outlives_its_limit_while_it_gets_on_or_waits_for_our_answer_and_no_longer() {
    let (transport, peer) = ChannelTransport::pair();
    std::thread::spawn(move || {
        let tell = |message: Value| peer.to_client.send(message).unwrap();
        while let Ok(asked) = peer.from_client.recv() {
            if asked["method"] == "initialize" {
                tell(crate::common::init_result(&asked["id"]));
            } else if asked["method"] == "tools/call" {
                let steps = (CALL_LIMIT.as_millis() + 500) / 100;
                for step in 0..steps {
                    std::thread::sleep(Duration::from_millis(100));
                    tell(
                        json!({"jsonrpc": "2.0", "method": "notifications/progress", "params":
                        {"progressToken": asked["params"]["_meta"]["progressToken"], "progress": step}}),
                    );
                }
                tell(
                    json!({"jsonrpc": "2.0", "id": "s", "method": "sampling/createMessage",
                    "params": {}}),
                );
                let answer = peer.from_client.recv().unwrap();
                assert_eq!(answer["id"], "s", "the call was given up: {answer}");
                if asked["params"]["name"] == "reflect" {
                    tell(json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"content": []}}));
                    continue;
                }
                // What it asks for other calls pauses this one's clock and doesn't wind it back.
                for id in 0.. {
                    std::thread::sleep(Duration::from_millis(100));
                    tell(
                        json!({"jsonrpc": "2.0", "id": id, "method": "elicitation/create", "params": {}}),
                    );
                    if peer.from_client.recv().unwrap()["method"] == "notifications/cancelled" {
                        break;
                    }
                }
            }
        }
    });
    let options = ClientOptions {
        call_timeout: CALL_LIMIT,
        ..ClientOptions::default()
    };
    let client = Client::connect(Box::new(transport), Arc::new(SlowThinker), options).unwrap();
    client
        .call_tool_cancellable("reflect", json!({}), &CancelToken::new())
        .unwrap();
    let hung = client.call_tool_cancellable("hang", json!({}), &CancelToken::new());
    assert!(matches!(hung, Err(McpError::Timeout { .. })), "{hung:?}");
    let fixed = Some(Duration::from_millis(500));
    let ended = client.call_tool_keyed("reflect", json!({}), None, None, fixed);
    assert!(matches!(ended, Err(McpError::Timeout { .. })), "{ended:?}");
}

/// Friends, for one, goes on with a call it was told is cancelled, and answers it.
#[test]
fn a_call_given_up_on_counts_until_it_is_answered_or_the_server_falls_silent() {
    struct Thinks(std::sync::Mutex<std::sync::mpsc::Receiver<()>>);
    impl ClientHandler for Thinks {
        fn supports_sampling(&self) -> bool {
            true
        }
        fn create_message(&self, _: &Value) -> Result<Value, RpcError> {
            let _ = self.0.lock().unwrap().recv();
            Ok(json!({}))
        }
    }
    // Too short for a busy machine to see a call counted before it is answered, so that has a long one.
    let silence = Duration::from_millis(300);
    for counts in [Duration::from_secs(600), silence] {
        let (transport, peer) = ChannelTransport::pair();
        let tell = move |message| peer.to_client.send(message).unwrap();
        let hears = move || peer.from_client.recv_timeout(PATIENCE).unwrap();
        let (done_thinking, thinks) = std::sync::mpsc::channel();
        let options = ClientOptions {
            given_up_counts: counts,
            ..ClientOptions::default()
        };
        let client = std::thread::scope(|threads| {
            let handler = Arc::new(Thinks(std::sync::Mutex::new(thinks)));
            let client = threads.spawn(|| Client::connect(Box::new(transport), handler, options));
            tell(crate::common::init_result(&hears()["id"]));
            client.join().unwrap().unwrap()
        });
        let hears_method = |method: &str| {
            loop {
                let message = hears();
                if message["method"] == method {
                    return message;
                }
            }
        };
        let gives_up = |timed_out: bool| {
            let stop = CancelToken::new();
            let limit = timed_out.then_some(Duration::from_millis(20));
            if !timed_out {
                stop.cancel();
            }
            let ended = client.call_tool_keyed("save", json!({}), None, Some(&stop), limit);
            assert!(ended.is_err());
            hears_method("tools/call")["id"].clone()
        };

        assert!(!client.works_on_given_up());
        if counts > silence {
            for timed_out in [true, false] {
                let id = gives_up(timed_out);
                assert!(client.works_on_given_up());
                tell(json!({"jsonrpc": "2.0", "id": id, "result": {"content": []}}));
                let asked = std::time::Instant::now();
                while client.works_on_given_up() {
                    assert!(asked.elapsed() < PATIENCE);
                }
            }

            continue;
        }

        // It asks for the model, so it is still at it however long the answer takes.
        gives_up(false);
        tell(json!({"jsonrpc": "2.0", "id": 7, "method": "sampling/createMessage", "params": {}}));
        tell(json!({"jsonrpc": "2.0", "id": 8, "method": "ping"}));
        while hears()["id"] != 8 {}
        std::thread::sleep(silence * 2);
        assert!(client.works_on_given_up());
        done_thinking.send(()).unwrap();
        while hears()["id"] != 7 {}
        // Then it may write, until it has been silent for as long as counts.
        let asked = std::time::Instant::now();
        while client.works_on_given_up() {
            assert!(asked.elapsed() < PATIENCE);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

struct Scripted {
    sampling: bool,
}

impl ClientHandler for Scripted {
    fn supports_sampling(&self) -> bool {
        self.sampling
    }
}

/// Plays the server by hand to exercise server-initiated requests.
fn manual_server(
    client_roots: Vec<Root>,
    handler: Arc<dyn ClientHandler>,
) -> (
    Client,
    std::sync::mpsc::Receiver<Value>,
    std::sync::mpsc::Sender<Value>,
    Value,
) {
    let (transport, peer) = ChannelTransport::pair();
    let to_client = peer.to_client.clone();
    let (seen_tx, seen_rx) = std::sync::mpsc::channel();
    let from_client = peer.from_client;
    let (init_tx, init_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(msg) = from_client.recv() {
            if msg["method"] == "initialize" {
                let _ = init_tx.send(msg.clone());
                let _ = to_client.send(crate::common::init_result(&msg["id"]));
            } else {
                let _ = seen_tx.send(msg);
            }
        }
    });
    let reply_tx = peer.to_client;
    let options = ClientOptions {
        roots: client_roots,
        ..ClientOptions::default()
    };
    let client = Client::connect(Box::new(transport), handler, options).unwrap();
    let init = init_rx.recv_timeout(PATIENCE).unwrap();
    (client, seen_rx, reply_tx, init)
}

fn next_non_notification(rx: &std::sync::mpsc::Receiver<Value>) -> Value {
    loop {
        let m = rx.recv_timeout(PATIENCE).unwrap();
        if m.get("id").is_some() {
            return m;
        }
    }
}

#[test]
fn initialize_advertises_only_what_the_client_handles() {
    let (_c, _seen, _tx, init) = manual_server(
        vec![Root::new("file:///work", Some("work"))],
        Arc::new(DefaultHandler),
    );
    let p = &init["params"];
    assert_eq!(p["protocolVersion"], "2025-11-25");
    assert!(p["capabilities"].get("roots").is_some());
    assert!(p["capabilities"].get("sampling").is_none());
    assert!(p["capabilities"].get("elicitation").is_none());
    let (_c, _seen, _tx, init) = manual_server(vec![], Arc::new(Scripted { sampling: true }));
    assert!(init["params"]["capabilities"].get("sampling").is_some());
}

#[test]
fn server_requests_are_answered_with_safe_defaults() {
    let (client, seen, tx, _init) = manual_server(
        vec![Root::new("file:///work", Some("work"))],
        Arc::new(DefaultHandler),
    );
    let ask = |id: u64, method: &str| {
        tx.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":{}}))
            .unwrap();
        next_non_notification(&seen)
    };
    let roots = ask(100, "roots/list");
    assert_eq!(roots["result"]["roots"][0]["uri"], "file:///work");
    let sampling = ask(101, "sampling/createMessage");
    assert!(
        sampling["error"]["message"]
            .as_str()
            .unwrap()
            .contains("refused")
    );
    let elicit = ask(102, "elicitation/create");
    assert_eq!(elicit["result"]["action"], "decline");
    let ping = ask(103, "ping");
    assert!(ping.get("result").is_some());
    let unknown = ask(104, "frobnicate");
    assert_eq!(unknown["error"]["code"], -32601);

    client
        .set_roots(vec![Root::new("file:///other", None)])
        .unwrap();
    let changed = seen.recv_timeout(PATIENCE).unwrap();
    assert_eq!(changed["method"], "notifications/roots/list_changed");
    let roots = ask(105, "roots/list");
    assert_eq!(roots["result"]["roots"][0]["uri"], "file:///other");
}

#[test]
fn unsupported_server_version_fails_the_handshake() {
    let (transport, peer) = ChannelTransport::pair();
    std::thread::spawn(move || {
        if let Ok(msg) = peer.from_client.recv() {
            let _ = peer.to_client.send(json!({"jsonrpc":"2.0","id":msg["id"],"result":{
                "protocolVersion":"1999-01-01","capabilities":{},"serverInfo":{"name":"x","version":"1"}}}));
        }
        std::thread::sleep(Duration::from_millis(500));
    });
    let err = Client::connect(
        Box::new(transport),
        Arc::new(DefaultHandler),
        ClientOptions::default(),
    )
    .err()
    .unwrap();
    assert!(matches!(err, McpError::Protocol(_)));
}

#[test]
fn resources_and_prompts_round_trip_with_app_views() {
    use ouro_mcp::{AppView, OuroBackend, TurnDriver};
    struct D;
    impl TurnDriver for D {
        fn status(&self) -> Value {
            json!({"healthy": true})
        }
        fn search(&self, q: &str) -> Value {
            json!([q])
        }
        fn delegate(&self, t: &str) -> Value {
            json!({"task": t})
        }
    }
    let srv = ouro_mcp::McpServer::new(Arc::new(OuroBackend::new(D)));
    let (transport, peer) = ChannelTransport::pair();
    serve_in_memory(&srv, peer);
    let client = Client::connect(
        Box::new(transport),
        Arc::new(DefaultHandler),
        ClientOptions::default(),
    )
    .unwrap();

    let tools = client.tools().unwrap();
    let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
    for n in ["ouro_status", "ouro_search", "ouro_delegate"] {
        assert!(names.contains(&n), "{n}");
    }
    let status = tools.iter().find(|t| t.name == "ouro_status").unwrap();
    assert_eq!(
        status.meta.as_ref().unwrap()["ui"]["resourceUri"],
        "ui://ouro/status"
    );
    let res = client.resources().unwrap();
    let view = res.iter().find(|r| r.uri == "ui://ouro/status").unwrap();
    assert_eq!(view.mime_type.as_deref(), Some("text/html;profile=mcp-app"));
    let contents = client.read_resource("ui://ouro/status").unwrap();
    let html = contents[0].text.as_deref().unwrap();
    assert!(html.contains("<html") && !html.contains("http://") && !html.contains("https://"));
    assert!(matches!(
        client.read_resource("ui://missing"),
        Err(McpError::Rpc(_))
    ));

    let st = client.call_tool("ouro_status", json!({})).unwrap();
    assert_eq!(st.structured_content.unwrap()["healthy"], true);
    let missing = client.call_tool("ouro_search", json!({})).unwrap();
    assert!(missing.is_error);
    let _ = AppView::new("ui://x", "x", "<html></html>");
}

#[test]
fn ouro_status_keeps_one_observation_instead_of_reading_a_separate_projection() {
    use ouro_mcp::{OuroBackend, TurnDriver};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct D {
        status: Value,
        status_calls: Arc<AtomicUsize>,
        view_calls: Arc<AtomicUsize>,
    }

    impl TurnDriver for D {
        fn status(&self) -> Value {
            self.status_calls.fetch_add(1, Ordering::SeqCst);
            self.status.clone()
        }
        fn composed_ui(&self, view: &str) -> Option<Value> {
            assert_eq!(view, "status");
            self.view_calls.fetch_add(1, Ordering::SeqCst);
            Some(json!({"data": {"prebuilt": true}}))
        }
        fn search(&self, _: &str) -> Value {
            unreachable!()
        }
        fn delegate(&self, _: &str) -> Value {
            unreachable!()
        }
    }

    for status in [
        json!({"status": "partial", "ready": false, "paused": null,
            "measured": 3, "state": {"records": null, "unread": ["records", "paused"],
                "read_error": "status read deadline expired"}}),
        json!({"status": "running", "ready": true}),
        json!({"status": "running", "ready": false, "error": "known connection fault"}),
    ] {
        let status_calls = Arc::new(AtomicUsize::new(0));
        let view_calls = Arc::new(AtomicUsize::new(0));
        let backend = OuroBackend::new(D {
            status: status.clone(),
            status_calls: status_calls.clone(),
            view_calls: view_calls.clone(),
        });
        let srv = ouro_mcp::McpServer::new(Arc::new(backend));
        let (transport, peer) = ChannelTransport::pair();
        serve_in_memory(&srv, peer);
        let client = Client::connect(
            Box::new(transport),
            Arc::new(DefaultHandler),
            ClientOptions::default(),
        )
        .unwrap();
        let answer = client.call_tool("ouro_status", json!({})).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&answer.text()).unwrap(),
            status
        );
        assert_eq!(status_calls.load(Ordering::SeqCst), 1);
        assert_eq!(view_calls.load(Ordering::SeqCst), 0);
        let mut structured = answer.structured_content.unwrap();
        let view = structured.as_object_mut().unwrap().remove("ouro").unwrap();
        assert_eq!(structured, status);
        assert_eq!(view["data"], status);
        assert_eq!(view["tree"]["component"], "Card");
    }
}

#[test]
fn invalid_composed_status_is_not_a_successful_observation() {
    for reply in [
        Err("synthetic connection failure".to_string()),
        Ok(json!({})),
        Ok(json!({"structuredContent": {"ouro": {"data": {}}}})),
        Ok(json!({"structuredContent": {"ouro": {"data": {"status": "ready", "ready": true}}}})),
        Ok(json!({"structuredContent": {"ouro": {
            "data": {"status": "ready", "ready": true}, "tree": {"component": null}
        }}})),
    ] {
        let (status, view) = ouro_mcp::status_from_composed(reply);
        assert_eq!(status["ready"], false);
        assert!(status["error"].is_string(), "{status}");
        assert!(view.is_none());
    }
}

#[test]
fn a_keyed_call_tells_the_server_its_key() {
    let (client, seen, tx, _init) = manual_server(vec![], Arc::new(DefaultHandler));
    let calling = std::thread::spawn(move || {
        client
            .call_tool_keyed("book", json!({"for": 2}), Some("k1"), None, None)
            .unwrap();
    });
    let asked = next_non_notification(&seen);
    assert_eq!(
        asked["params"],
        json!({"name": "book", "arguments": {"for": 2},
            "_meta": {"bot.ouroboros/idempotency-key": "k1"}})
    );
    tx.send(json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"content": []}}))
        .unwrap();
    calling.join().unwrap();
}

#[test]
fn a_call_names_its_limit_once_and_grows_only_with_its_own_progress() {
    let (client, seen, tx, _init) = manual_server(vec![], Arc::new(DefaultHandler));
    let turn = CancelToken::new();
    let caller = turn.clone();
    let calling = std::thread::spawn(move || {
        client
            .call_tool_cancellable("build", json!({}), &caller)
            .unwrap();
        client
    });
    let asked = next_non_notification(&seen);
    let token = asked["params"]["_meta"]["progressToken"].clone();
    let started = turn.progress();
    assert_eq!(started.limit, ClientOptions::default().call_timeout);
    let progress = |token: Value| {
        let params = json!({"progressToken": token, "progress": 1});
        tx.send(json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": params}))
            .unwrap();
    };
    progress(json!(9_999));
    progress(token.clone());
    let deadline = std::time::Instant::now() + PATIENCE;
    while turn.beats() == started.beats && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let after = turn.progress();
    assert_eq!(
        after.beats,
        started.beats + 1,
        "another call's is not this turn's"
    );
    assert_eq!((after.call, after.limit), (started.call, started.limit));
    tx.send(json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"content": []}}))
        .unwrap();
    let _client = calling.join().unwrap();
    assert_eq!(turn.progress().call, 0, "the call is over");
}
