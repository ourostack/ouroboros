//! A bundle MCP server configured with `"sampling": true` can ask the agent's own model to think
//! for it, and gets the answer from the sampler the daemon installs. A server without the key is
//! refused, as before. The mock server is this test binary, run with `--ignored`.

use ouro_core::redact::SecretRedactor;
use ouro_core::{ToolCall, ToolContext, ToolExecutor, Trust};
use ouro_daemon::credentials::CredentialManager;
use ouro_daemon::hands::mcp_client::{McpClientTools, McpEntryTransport, McpServerEntry};
use ouro_mcp::{ClientHandler, RpcError};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// On `tools/call think`, asks the client to sample, then returns what came back (or the refusal).
#[test]
#[ignore = "run as a child process by the tests below"]
fn mock_sampling_server() {
    println!();
    let mut out = std::io::stdout();
    let mut lines = std::io::stdin().lock().lines();
    let mut send = |value: Value| {
        writeln!(out, "{value}").unwrap();
        out.flush().unwrap();
    };
    while let Some(Ok(line)) = lines.next() {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let result = match message["method"].as_str().unwrap_or_default() {
            "initialize" => json!({
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock", "version": "1.0.0"},
                "clientCanSample": message["params"]["capabilities"].get("sampling").is_some(),
            }),
            "tools/list" => json!({"tools": [{
                "name": "think",
                "description": "Think with the client's model",
                "inputSchema": {"type": "object"},
            }]}),
            "tools/call" => {
                send(json!({
                    "jsonrpc": "2.0",
                    "id": "s1",
                    "method": "sampling/createMessage",
                    "params": {
                        "messages": [{"role": "user", "content": {"type": "text", "text": "what happened?"}}],
                        "maxTokens": 100,
                    },
                }));
                let reply: Value = loop {
                    let Some(Ok(line)) = lines.next() else { return };
                    let Ok(reply) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if reply.get("id") == Some(&json!("s1")) {
                        break reply;
                    }
                };
                let text = reply["result"]["content"]["text"]
                    .as_str()
                    .map(|t| format!("sampled: {t}"))
                    .unwrap_or_else(|| format!("refused: {}", reply["error"]["message"]));
                json!({"content": [{"type": "text", "text": text}], "isError": false})
            }
            _ => json!({}),
        };
        send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }
}

struct Echo(Mutex<Vec<Value>>, Duration);

impl ClientHandler for Echo {
    fn supports_sampling(&self) -> bool {
        true
    }
    fn create_message(&self, params: &Value) -> Result<Value, RpcError> {
        self.0.lock().unwrap().push(params.clone());
        std::thread::sleep(self.1);
        Ok(
            json!({"role": "assistant", "content": {"type": "text", "text": "a quiet room"}, "model": "m"}),
        )
    }
}

fn entry(name: &str, sampling: bool) -> McpServerEntry {
    McpServerEntry {
        name: name.into(),
        transport: McpEntryTransport::Stdio {
            command: std::env::current_exe()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            args: [
                "--ignored",
                "--exact",
                "mcp_sampling::mock_sampling_server",
                "--nocapture",
                "--test-threads=1",
            ]
            .map(String::from)
            .to_vec(),
            env: Vec::new(),
            cwd: None,
        },
        require_approval: false,
        sampling,
    }
}

fn tools(entries: Vec<McpServerEntry>, sampler: Arc<Echo>) -> McpClientTools {
    let dir = tempfile::tempdir().unwrap();
    let redactor = Arc::new(SecretRedactor::new());
    let credentials = Arc::new(CredentialManager::new("mock", Arc::clone(&redactor)));
    McpClientTools::from_entries(dir.keep(), entries, Vec::new(), credentials, redactor)
        .with_timeout(Duration::from_secs(20))
        .with_sampler(sampler)
}

#[test]
fn only_a_server_configured_for_sampling_reaches_the_agents_model() {
    let sampler = Arc::new(Echo(Mutex::default(), Duration::ZERO));
    let mcp = tools(
        vec![entry("friends", true), entry("other", false)],
        Arc::clone(&sampler),
    );

    let answer = mcp.call("friends", "think", json!({})).unwrap().unwrap();
    assert_eq!(answer, json!("sampled: a quiet room"));
    let asked = sampler.0.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["messages"][0]["content"]["text"], "what happened?");

    let refused = mcp.call("other", "think", json!({})).unwrap().unwrap();
    assert!(
        refused.as_str().unwrap().starts_with("refused:"),
        "{refused}"
    );
    assert_eq!(sampler.0.lock().unwrap().len(), 1);

    assert!(mcp.call("absent", "think", json!({})).is_none());
}

#[test]
fn a_slow_answer_from_our_model_fails_no_call_but_the_daemons_own() {
    // #5119, 2026-12-29: healthy startup and call gaps get at least ten seconds.
    let sampler = Arc::new(Echo(Mutex::default(), Duration::from_secs(11)));
    let mcp =
        tools(vec![entry("friends", true)], sampler).with_call_timeout(Duration::from_secs(10));
    let call = ToolCall {
        id: "t".into(),
        name: "mcp__friends__think".into(),
        input: json!({}),
    };
    let ctx = ToolContext {
        bundle_id: "mock".into(),
        session_id: "s".into(),
        trust: Trust::Family,
        approved: false,
        subagent_depth: 0,
        action_key: None,
        room_bytes: None,
    };
    let outcome = mcp.execute(&call, &ctx);
    assert!(!outcome.is_error, "{}", outcome.content);
    assert_eq!(outcome.content, "sampled: a quiet room");

    // Every turn waits for the daemon's own calls, so those don't wait for the model.
    let mcp = mcp.with_timeout(Duration::from_secs(3));
    let ended = mcp.call("friends", "think", json!({})).unwrap();
    let why = ended.unwrap_err();
    assert!(why.contains("did not finish within 3s"), "{why}");
    assert!(why.contains("check before you call it again"), "{why}");
}
