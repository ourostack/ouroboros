#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! The interactive control plane through the real `ouro-v2` entry points: `status` for people,
//! the `chat` REPL's model, context and compaction reports, and `mcp-serve` proxying to a live
//! daemon without ever running one message twice.

use ouro_cli::{EXIT_DONE, Output, run, run_with};
use ouro_daemon::{DaemonDescriptor, write_descriptor};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("plane.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(
        root.join("agent.json"),
        json!({
            "name": "plane",
            "outward": {"provider": "anthropic", "model": "claude-opus-5", "effort": "high"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}, "teams": {"enabled": false}},
            "context": {"max_tokens": 400_000},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Keep the plane steady.").unwrap();
    root
}

fn call(args: &[&str], stdin: &str) -> Output {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    run(&args, &mut Cursor::new(stdin.as_bytes().to_vec()))
}

#[test]
fn status_shows_each_lane_the_work_waiting_and_the_senses_at_a_glance() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();

    let text = call(&["status", "--bundle", b], "");
    assert_eq!(text.exit, EXIT_DONE);
    let lines: Vec<&str> = text.stdout.lines().collect();
    assert_eq!(
        lines,
        [
            "agent plane: ready",
            "  outward: anthropic/claude-opus-5, effort high, 400k window (compaction at 288k)",
            "  inner: synthetic/synthetic-1, effort provider default, 200k window (compaction at 144k)",
            "  work: 0 approval(s) waiting; 0 job(s) running",
            "  senses: cli configured, teams disabled",
        ]
    );

    let v: Value =
        serde_json::from_str(&call(&["status", "--bundle", b, "--json"], "").stdout).unwrap();
    assert_eq!(
        v["summary"], "agent plane: ready",
        "the summary stays one line"
    );
    assert_eq!(v["data"]["lanes"]["outward"]["effort"], "high");
    assert_eq!(v["data"]["lanes"]["outward"]["context_window"], 400_000);
    assert_eq!(v["data"]["lanes"]["inner"]["model"], "synthetic-1");
}

#[test]
fn chat_reports_the_model_that_answers_and_how_it_compacted() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();
    let long = "please keep track of the launch checklist ".repeat(25);
    let script = format!("{long}\n{long}\n{long}\n{long}\n/status\n/compact\n/quit\n");

    let out = call(&["chat", "--bundle", b, "--synthetic", "--json"], &script);
    assert_eq!(out.exit, EXIT_DONE, "{}", out.stderr);
    let v: Value = serde_json::from_str(&out.stdout).unwrap();
    let transcript = v["data"]["transcript"].as_array().unwrap();
    let entry = |command: &str| {
        transcript
            .iter()
            .find(|t| t["command"] == command)
            .unwrap_or_else(|| panic!("no {command} in {transcript:?}"))
    };

    let status = entry("/status");
    assert_eq!(
        status["model"], "synthetic",
        "--synthetic answers, not agent.json"
    );
    assert_eq!(status["lane"]["model"], "claude-opus-5");
    assert_eq!(status["lane"]["effort"], "high");
    assert_eq!(status["context"]["context_window"], 400_000);
    assert!(
        status["context"]["session_text_tokens_estimate"]
            .as_u64()
            .unwrap()
            > 500
    );

    let compact = entry("/compact");
    assert_eq!(compact["data"]["compacted"], true);
    assert_eq!(compact["summary"]["kind"], "model");
    assert_eq!(compact["summary"]["model"], "synthetic");
}

/// What the mock daemon does with one request.
enum Reply {
    HangUp,
    Json(Value),
}

#[derive(Debug)]
struct Seen {
    method: String,
    path: String,
    body: Value,
}

/// A loopback daemon stand-in: one scripted reply per connection, every request recorded.
fn mock_daemon(replies: Vec<Reply>) -> (String, mpsc::Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for reply in replies {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let _ = tx.send(read_request(&stream));
            if let Reply::Json(body) = reply {
                respond(stream, &body);
            }
        }
    });
    (addr, rx)
}

fn read_request(stream: &TcpStream) -> Seen {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let mut parts = line.split_whitespace();
    let (method, path) = (
        parts.next().unwrap_or_default().to_string(),
        parts.next().unwrap_or_default().to_string(),
    );
    let mut len = 0usize;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((k, v)) = header.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body).unwrap();
    Seen {
        method,
        path,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    }
}

fn respond(mut stream: TcpStream, body: &Value) {
    let text = body.to_string();
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        text.len()
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(text.as_bytes()).unwrap();
}

/// The MCP server's stdout, shared with the test.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn replies(&self) -> Vec<Value> {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }
}

/// Stdin for an MCP client that sends its requests, then stays connected until the reply to
/// `wait_for` arrives (closing stdin early would cancel the request in flight).
struct Client {
    requests: Cursor<Vec<u8>>,
    out: Captured,
    wait_for: Value,
}

impl Read for Client {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.requests.read(buf)?;
        if n > 0 {
            return Ok(n);
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline
            && !self.out.replies().iter().any(|r| r["id"] == self.wait_for)
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(0)
    }
}

#[test]
fn mcp_serve_resends_a_lost_turn_to_the_live_daemon_with_the_same_key() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (addr, seen) = mock_daemon(vec![
        Reply::Json(json!({"ok": true})),
        Reply::HangUp,
        Reply::Json(
            json!({"status": "duplicate", "text": "already handled; the model was not called again"}),
        ),
    ]);
    write_descriptor(
        &root,
        &DaemonDescriptor {
            pid: 1,
            addr,
            token: "live-token".into(),
            agent: "plane".into(),
            started_at_ms: 1,
            sense_socket: None,
        },
    )
    .unwrap();

    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "ouro_send_message", "arguments": {"session": "proxy", "message": "ship it"}}}),
    ]
    .iter()
    .map(|r| format!("{r}\n"))
    .collect::<String>();
    let out = Captured::default();
    let mut stdin = Client {
        requests: Cursor::new(requests.into_bytes()),
        out: out.clone(),
        wait_for: json!(2),
    };
    let args: Vec<String> = ["mcp-serve", "--bundle", root.to_str().unwrap()]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let result = run_with(&args, &mut stdin, Some(Box::new(out.clone())));
    assert_eq!(result.exit, EXIT_DONE, "{}", result.stderr);

    let replies = out.replies();
    let turn = replies.iter().find(|r| r["id"] == json!(2)).unwrap();
    assert_eq!(turn["result"]["structuredContent"]["status"], "duplicate");

    let requests: Vec<Seen> = seen.try_iter().collect();
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert_eq!(
        (requests[0].method.as_str(), requests[0].path.as_str()),
        ("GET", "/v1/health")
    );
    let posts = &requests[1..];
    for p in posts {
        assert_eq!(p.path, "/v1/conversations/proxy/messages");
        assert_eq!(p.body["message"], "ship it");
    }
    let key = posts[0].body["inbound_key"].as_str().unwrap();
    assert!(key.starts_with("mcp-turn:proxy:"), "{key}");
    assert_eq!(
        posts[1].body["inbound_key"], key,
        "the retry reuses the key"
    );
}
