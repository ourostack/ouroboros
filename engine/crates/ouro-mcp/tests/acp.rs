use ouro_core::CancelToken;
use ouro_mcp::{
    AcpStopReason, AgentDriver, ApprovalRequest, DriverEvent, DriverOutcome, ToolStatus,
    flatten_prompt, serve_acp,
};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Mutex;
use std::sync::mpsc::channel;
use std::time::Duration;

#[derive(Default)]
struct Driver {
    started: Mutex<Vec<(String, String, Vec<Value>)>>,
}

impl AgentDriver for Driver {
    fn session_started(&self, id: &str, cwd: &str, servers: &[Value]) {
        self.started
            .lock()
            .unwrap()
            .push((id.into(), cwd.into(), servers.to_vec()));
    }

    fn prompt(
        &self,
        _session: &str,
        text: &str,
        emit: &mut dyn FnMut(DriverEvent),
        cancel: &CancelToken,
    ) -> DriverOutcome {
        match text {
            "wait" => {
                emit(DriverEvent::Text("started".into()));
                for _ in 0..500 {
                    if cancel.is_cancelled() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                DriverOutcome::done(AcpStopReason::EndTurn)
            }
            "danger" => DriverOutcome {
                stop: AcpStopReason::EndTurn,
                approval: Some(ApprovalRequest {
                    id: "ap1".into(),
                    title: "rm -rf".into(),
                    detail: json!({"cmd": "rm"}),
                }),
            },
            "max" => DriverOutcome::done(AcpStopReason::MaxTokens),
            "refuse" => DriverOutcome::done(AcpStopReason::Refusal),
            other => {
                emit(DriverEvent::Text("heard: ".into()));
                emit(DriverEvent::Text(other.into()));
                emit(DriverEvent::ToolCall {
                    id: "t1".into(),
                    title: "Read file".into(),
                    kind: "read".into(),
                    raw_input: Some(json!({"path": "a"})),
                });
                emit(DriverEvent::ToolCallUpdate {
                    id: "t1".into(),
                    status: ToolStatus::Completed,
                    content: Some("done".into()),
                });
                DriverOutcome::done(AcpStopReason::EndTurn)
            }
        }
    }

    fn answer_approval(
        &self,
        _session: &str,
        _approval: &ApprovalRequest,
        allowed: bool,
        emit: &mut dyn FnMut(DriverEvent),
        _cancel: &CancelToken,
    ) -> DriverOutcome {
        emit(DriverEvent::Text(
            if allowed { "allowed" } else { "rejected" }.into(),
        ));
        DriverOutcome::done(AcpStopReason::EndTurn)
    }
}

struct Editor {
    stream: TcpStream,
    lines: BufReader<TcpStream>,
}

impl Editor {
    fn send(&mut self, v: Value) {
        let mut line = v.to_string();
        line.push('\n');
        self.stream.write_all(line.as_bytes()).unwrap();
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        self.lines.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        self.recv()
    }

    fn new_session(&mut self) -> String {
        let r = self.call(
            2,
            "session/new",
            json!({"cwd": "/work", "mcpServers": [{"name":"x","type":"http","url":"http://h"}]}),
        );
        r["result"]["sessionId"].as_str().unwrap().to_string()
    }
}

fn with_agent<T>(f: impl FnOnce(&mut Editor, &Driver) -> T) -> T {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let driver = Driver::default();
    std::thread::scope(|s| {
        let server = s.spawn(|| {
            let (conn, _) = listener.accept().unwrap();
            serve_acp(conn.try_clone().unwrap(), conn, &driver).unwrap();
        });
        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut editor = Editor {
            lines: BufReader::new(stream.try_clone().unwrap()),
            stream,
        };
        let out = f(&mut editor, &driver);
        drop(editor);
        server.join().unwrap();
        out
    })
}

#[test]
fn initialize_declares_exact_capabilities() {
    with_agent(|e, _| {
        let r = e.call(
            1,
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        );
        let res = &r["result"];
        assert_eq!(res["protocolVersion"], 1);
        assert_eq!(
            res["agentCapabilities"],
            json!({"loadSession": true,
                   "promptCapabilities": {"image": false, "audio": false, "embeddedContext": true},
                   "mcpCapabilities": {"http": true, "sse": false}})
        );
        assert_eq!(res["authMethods"], json!([]));
        assert_eq!(res["agentInfo"]["version"], ouro_core::build::VERSION);
    });
}

#[test]
fn an_id_with_no_saved_chat_is_not_found() {
    with_agent(|e, _| {
        let mut load = |id: Value| {
            let params = json!({"sessionId": id, "cwd": "/work", "mcpServers": []});
            e.call(1, "session/load", params)["error"]["code"].clone()
        };
        assert_eq!(load(json!("sess_0123456789abcdef")), -32002);
        // Never an id `session/new` made: the driver isn't asked.
        assert_eq!(load(json!("../../secrets")), -32002);
        assert_eq!(load(Value::Null), -32602);
    });
}

#[test]
fn session_and_method_errors() {
    with_agent(|e, driver| {
        let rel = e.call(
            1,
            "session/new",
            json!({"cwd": "relative/path", "mcpServers": []}),
        );
        assert_eq!(rel["error"]["code"], -32602);
        let id = e.new_session();
        let started = driver.started.lock().unwrap();
        assert_eq!(started[0].0, id);
        assert_eq!(started[0].1, "/work");
        assert_eq!(started[0].2[0]["url"], "http://h");
        drop(started);
        let win = e.call(3, "session/new", json!({"cwd": "C:\\Users\\me"}));
        assert!(win["result"]["sessionId"].is_string());
        let unknown_method = e.call(4, "session/frobnicate", json!({}));
        assert_eq!(unknown_method["error"]["code"], -32601);
        let unknown_session = e.call(
            5,
            "session/prompt",
            json!({"sessionId": "ghost", "prompt": []}),
        );
        assert_eq!(unknown_session["error"]["code"], -32602);
        e.stream.write_all(b"not json\n").unwrap();
        assert_eq!(e.recv()["error"]["code"], -32700);
    });
}

#[test]
fn prompt_streams_updates_then_stop_reason() {
    with_agent(|e, _| {
        let sid = e.new_session();
        e.send(
            json!({"jsonrpc":"2.0","id":10,"method":"session/prompt","params":{
            "sessionId": sid,
            "prompt": [
                {"type":"text","text":"hi"},
                {"type":"resource_link","name":"doc","uri":"file:///doc.md"},
            ]}}),
        );
        let mut updates = Vec::new();
        let reply = loop {
            let m = e.recv();
            if m["method"] == "session/update" {
                assert_eq!(m["params"]["sessionId"], sid);
                updates.push(m["params"]["update"].clone());
            } else {
                break m;
            }
        };
        assert_eq!(reply["id"], 10);
        assert_eq!(reply["result"]["stopReason"], "end_turn");
        assert_eq!(updates[0]["sessionUpdate"], "agent_message_chunk");
        assert_eq!(
            updates[0]["content"],
            json!({"type":"text","text":"heard: "})
        );
        assert!(
            updates[1]["content"]["text"]
                .as_str()
                .unwrap()
                .contains("[doc](file:///doc.md)")
        );
        assert_eq!(
            updates[2],
            json!({"sessionUpdate":"tool_call","toolCallId":"t1","title":"Read file","kind":"read",
                   "status":"pending","rawInput":{"path":"a"}})
        );
        assert_eq!(
            updates[3],
            json!({"sessionUpdate":"tool_call_update","toolCallId":"t1","status":"completed",
                   "content":[{"type":"content","content":{"type":"text","text":"done"}}]})
        );
        for (text, stop) in [("max", "max_tokens"), ("refuse", "refusal")] {
            let r = e.call(
                11,
                "session/prompt",
                json!({"sessionId": sid, "prompt":[{"type":"text","text":text}]}),
            );
            assert_eq!(r["result"]["stopReason"], stop);
        }
    });
}

fn approval_round(outcome: Value) -> (Value, Vec<Value>) {
    with_agent(|e, _| {
        let sid = e.new_session();
        e.send(
            json!({"jsonrpc":"2.0","id":20,"method":"session/prompt","params":{
            "sessionId": sid, "prompt":[{"type":"text","text":"danger"}]}}),
        );
        let ask = e.recv();
        assert_eq!(ask["method"], "session/request_permission");
        assert_eq!(ask["params"]["sessionId"], sid);
        assert_eq!(ask["params"]["toolCall"]["toolCallId"], "ap1");
        let kinds: Vec<_> = ask["params"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["kind"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(kinds, ["allow_once", "reject_once"]);
        e.send(json!({"jsonrpc":"2.0","id":ask["id"],"result":{"outcome":outcome}}));
        let mut updates = Vec::new();
        loop {
            let m = e.recv();
            if m["method"] == "session/update" {
                updates.push(m["params"]["update"].clone());
            } else {
                return (m["result"]["stopReason"].clone(), updates);
            }
        }
    })
}

#[test]
fn permission_requests_feed_the_answer_back() {
    let (stop, updates) = approval_round(json!({"outcome":"selected","optionId":"allow_once"}));
    assert_eq!(stop, "end_turn");
    assert_eq!(updates[0]["content"]["text"], "allowed");
    let (_, updates) = approval_round(json!({"outcome":"selected","optionId":"reject_once"}));
    assert_eq!(updates[0]["content"]["text"], "rejected");
    let (stop, updates) = approval_round(json!({"outcome":"cancelled"}));
    assert_eq!(stop, "cancelled");
    assert!(updates.is_empty());
}

#[test]
fn cancel_notification_is_honored_mid_prompt() {
    with_agent(|e, _| {
        let sid = e.new_session();
        e.send(
            json!({"jsonrpc":"2.0","id":30,"method":"session/prompt","params":{
            "sessionId": sid, "prompt":[{"type":"text","text":"wait"}]}}),
        );
        let first = e.recv();
        assert_eq!(first["params"]["update"]["content"]["text"], "started");
        let started = std::time::Instant::now();
        e.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId": sid}}));
        let reply = e.recv();
        assert_eq!(reply["result"]["stopReason"], "cancelled");
        assert!(started.elapsed() < Duration::from_secs(3));
        // The session is reusable after a cancel.
        let again = e.call(
            31,
            "session/prompt",
            json!({"sessionId": sid, "prompt":[{"type":"text","text":"max"}]}),
        );
        assert_eq!(again["result"]["stopReason"], "max_tokens");
    });
}

#[test]
fn disconnect_during_permission_wait_ends_the_server() {
    let (done_tx, done_rx) = channel();
    std::thread::spawn(move || {
        with_agent(|e, _| {
            let sid = e.new_session();
            e.send(
                json!({"jsonrpc":"2.0","id":40,"method":"session/prompt","params":{
                "sessionId": sid, "prompt":[{"type":"text","text":"danger"}]}}),
            );
            assert_eq!(e.recv()["method"], "session/request_permission");
        });
        let _ = done_tx.send(());
    });
    done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
}

#[test]
fn prompt_blocks_flatten_to_text() {
    let blocks = vec![
        json!({"type":"text","text":"first"}),
        json!({"type":"resource_link","uri":"file:///a"}),
        json!({"type":"resource","resource":{"uri":"file:///b.txt","text":"body"}}),
        json!({"type":"resource","resource":{"uri":"file:///c.bin","blob":"AAAA"}}),
        json!({"type":"image","data":"x","mimeType":"image/png"}),
        json!({"type":"drawing","strokes":[]}),
        json!({"body":"no type"}),
    ];
    let text = flatten_prompt(&blocks);
    assert!(text.starts_with("first"));
    assert!(text.contains("file:///a"));
    assert!(text.contains("file:///b.txt:\nbody"));
    assert!(text.contains("[binary resource: file:///c.bin]"));
    for left_out in ["image", "drawing", "something of no known kind"] {
        let line = format!("[{left_out} left out: only text reaches you through this editor]");
        assert!(text.contains(&line), "{text}");
    }
}
