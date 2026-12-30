use crate::common::{Response, Script, TestBackend, init_result, server};
use ouro_core::exec::CancelToken;
use ouro_mcp::{
    BearerSource, Client, ClientEvent, ClientOptions, DefaultHandler, HttpServer, HttpTransport,
    HttpTransportOptions, McpError, Transport,
};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

fn connect(url: &str, options: HttpTransportOptions) -> Result<Client, McpError> {
    let transport = HttpTransport::new(url, options);
    Client::connect(
        Box::new(transport),
        Arc::new(DefaultHandler),
        ClientOptions::default(),
    )
}

fn quiet() -> HttpTransportOptions {
    HttpTransportOptions {
        listen: false,
        ..HttpTransportOptions::default()
    }
}

#[test]
fn headers_session_sse_and_delete() {
    let script = Script::start(|req| {
        if req.method == "DELETE" {
            return Response::empty(200);
        }
        let body = req.json();
        let id = &body["id"];
        match body["method"].as_str() {
            Some("initialize") => {
                Response::json(200, &init_result(id)).header("Mcp-Session-Id", "sess1")
            }
            Some("notifications/initialized") => Response::empty(202),
            Some("tools/list") => {
                // Multi-line data, an interleaved notification, and a response split mid-event.
                let note = r#"{"jsonrpc":"2.0","method":"notifications/message","params":{"level":"info"}}"#;
                let result = json!({"jsonrpc":"2.0","id":id,"result":{"tools":[{"name":"t1","inputSchema":{}}]}});
                let text = result.to_string();
                let (a, b) = text.split_at(text.find(',').unwrap() + 1);
                let first = format!("id: 7\nretry: 50\ndata: {note}\n\n");
                let second = format!(": comment\ndata: {a}\n");
                let third = format!("data: {b}\n\n");
                Response::sse(&[&first, &second, &third])
            }
            _ => Response::empty(400),
        }
    });
    let client = connect(&script.url("/mcp"), quiet()).unwrap();
    let tools = client.list_tools().unwrap();
    assert_eq!(tools[0].name, "t1");
    client.close();

    script.with_requests(|reqs| {
        let init = &reqs[0];
        let accept = init.header("accept").unwrap();
        assert!(accept.contains("application/json") && accept.contains("text/event-stream"));
        assert!(init.header("mcp-session-id").is_none());
        let list = reqs.iter().find(|r| r.body.contains("tools/list")).unwrap();
        assert_eq!(list.header("mcp-session-id"), Some("sess1"));
        assert_eq!(list.header("mcp-protocol-version"), Some("2025-11-25"));
        let initialized = reqs
            .iter()
            .find(|r| r.body.contains("notifications/initialized"))
            .unwrap();
        assert_eq!(initialized.header("mcp-session-id"), Some("sess1"));
    });
    assert_eq!(script.count("DELETE"), 1);
}

#[test]
fn expired_session_reinitializes_once_and_retries() {
    let inits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&inits);
    let script = Script::start(move |req| {
        let body = req.json();
        let id = &body["id"];
        match body["method"].as_str() {
            Some("initialize") => {
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                Response::json(200, &init_result(id)).header("Mcp-Session-Id", &format!("sess{n}"))
            }
            Some("tools/list") if req.header("mcp-session-id") == Some("sess1") => {
                Response::empty(404)
            }
            Some("tools/list") => Response::json(
                200,
                &json!({"jsonrpc":"2.0","id":id,"result":{"tools":[{"name":"fresh","inputSchema":{}}]}}),
            ),
            _ => Response::empty(202),
        }
    });
    let client = connect(&script.url("/mcp"), quiet()).unwrap();
    let tools = client.list_tools().unwrap();
    assert_eq!(tools[0].name, "fresh");
    assert_eq!(inits.load(Ordering::SeqCst), 2);
}

#[test]
fn a_reply_stream_that_ends_without_its_answer_fails_the_call() {
    let script = Script::start(|req| {
        let body = req.json();
        match body["method"].as_str() {
            Some("initialize") => Response::json(200, &init_result(&body["id"])),
            // An id on another stream says nothing about the one that ends.
            Some("tools/list") => {
                let listed = json!({"jsonrpc":"2.0","id":body["id"],"result":{"tools":[]}});
                Response::sse(&[&format!("id: 7\ndata: {listed}\n\n")])
            }
            Some("tools/call") => Response::sse(&[": working\n\n"]),
            _ => Response::empty(202),
        }
    });
    let client = connect(&script.url("/mcp"), quiet()).unwrap();
    client.list_tools().unwrap();
    let error = client.call_tool("build", json!({})).unwrap_err();
    assert!(
        matches!(&error, McpError::Transport(why) if why.contains("without an answer")),
        "{error}"
    );
}

/// `Content-Length` ends the stream with its last byte, as fast as a server can.
fn at_once(events: &str) -> Response {
    Response::sse(&[events]).header("Content-Length", &events.len().to_string())
}

#[test]
fn a_reply_stream_that_ends_right_after_its_answer_delivers_it() {
    let script = Script::start(|req| {
        let body = req.json();
        let answer = match body["method"].as_str() {
            Some("initialize") => init_result(&body["id"]),
            Some("tools/call") => json!({"jsonrpc":"2.0","id":body["id"],"result":{"content":[]}}),
            _ => return Response::empty(202),
        };
        at_once(&format!("data: {answer}\n\n"))
    });
    let client = connect(&script.url("/mcp"), quiet()).unwrap();
    for _ in 0..50 {
        client.call_tool("build", json!({})).unwrap();
    }
}

#[test]
fn a_reply_stream_that_ends_early_is_asked_for_the_rest_or_fails_the_call() {
    let script = Script::start(|req| {
        let body = req.json();
        match body["method"].as_str() {
            Some("initialize") => Response::json(200, &init_result(&body["id"])),
            Some("tools/call") => {
                let from = &body["params"]["name"];
                at_once(&format!(
                    "id: {}-{}\nretry: 10\ndata:\n\n",
                    from.as_str().unwrap(),
                    body["id"]
                ))
            }
            None if req.method == "GET" => {
                match req.header("last-event-id").unwrap().split_once('-') {
                    Some(("resumed", id)) => at_once(&format!(
                        "data: {}\n\n",
                        json!({"jsonrpc":"2.0","id":id.parse::<u64>().unwrap(),"result":{"content":[]}})
                    )),
                    _ => Response::empty(405),
                }
            }
            _ => Response::empty(202),
        }
    });
    let client = connect(&script.url("/mcp"), quiet()).unwrap();
    client.call_tool("resumed", json!({})).unwrap();
    let error = client.call_tool("gone", json!({})).unwrap_err();
    assert!(matches!(&error, McpError::Transport(_)), "{error}");
}

/// Servers number their questions from 0 or 1, as we number our requests.
#[test]
fn answering_a_question_with_the_calls_own_id_does_not_end_the_call() {
    let answered = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&answered);
    let script = Script::start(move |req| {
        let body = req.json();
        match body["method"].as_str() {
            Some("initialize") => Response::json(200, &init_result(&body["id"])),
            Some("tools/call") => {
                let ask = json!({"jsonrpc":"2.0","id":body["id"],"method":"ping"});
                at_once(&format!("id: 1\nretry: 10\ndata: {ask}\n\n"))
            }
            None if req.method == "GET" => {
                if seen.swap(false, Ordering::SeqCst) {
                    return Response::empty(405);
                }
                // Not before our answer has gone out and been taken.
                while !seen.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::thread::sleep(Duration::from_millis(100));
                at_once("id: 2\ndata:\n\n")
            }
            None => {
                seen.store(true, Ordering::SeqCst);
                Response::empty(202)
            }
            _ => Response::empty(202),
        }
    });
    let client = connect(&script.url("/mcp"), quiet()).unwrap();
    let limit = Some(Duration::from_secs(5));
    let error = client
        .call_tool_keyed("build", json!({}), None, None, limit)
        .unwrap_err();
    assert!(matches!(&error, McpError::Transport(_)), "{error}");
}

#[test]
fn a_reply_too_large_to_read_fails_the_call_and_is_not_asked_for_again() {
    let gets = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&gets);
    let script = Script::start(move |req| {
        let body = req.json();
        match body["method"].as_str() {
            Some("initialize") => Response::json(200, &init_result(&body["id"])),
            Some("tools/call") => at_once(&format!(
                "id: 1\nretry: 10\ndata:\n\ndata: {}\n\n",
                "x".repeat(9 * 1024 * 1024)
            )),
            None if req.method == "GET" => {
                seen.fetch_add(1, Ordering::SeqCst);
                Response::empty(405)
            }
            _ => Response::empty(202),
        }
    });
    let client = connect(&script.url("/mcp"), quiet()).unwrap();
    let error = client.call_tool("build", json!({})).unwrap_err();
    assert!(matches!(&error, McpError::Protocol(_)), "{error}");
    assert_eq!(gets.load(Ordering::SeqCst), 0);
}

#[test]
fn a_reply_that_stays_silent_times_out_and_is_not_a_lost_server() {
    let script = Script::start(|req| {
        let body = req.json();
        match body["method"].as_str() {
            Some("initialize") => Response::json(200, &init_result(&body["id"])),
            Some("tools/call") => {
                std::thread::sleep(Duration::from_secs(2));
                Response::empty(202)
            }
            _ => Response::empty(202),
        }
    });
    let options = HttpTransportOptions {
        read_timeout: Duration::from_millis(300),
        ..quiet()
    };
    // #5119: the short read limit belongs to the silent reply, not a healthy handshake.
    let http = HttpTransport::new(&script.url("/mcp"), options);
    let error = http
        .send(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"build","arguments":{}}}))
        .unwrap_err();
    assert!(matches!(&error, McpError::Timeout { .. }), "{error}");
}

#[test]
fn expired_discovery_cannot_request_another_page() {
    let script = Script::start(|req| {
        let body = req.json();
        match body["method"].as_str() {
            Some("initialize") => Response::json(200, &init_result(&body["id"])),
            Some("tools/list") => {
                // Healthy discovery may outlast the old one-second test budget (#5119).
                std::thread::sleep(Duration::from_millis(1100));
                Response::json(
                    200,
                    &json!({"jsonrpc":"2.0","id":body["id"],"result":{"tools":[],"nextCursor":"more"}}),
                )
            }
            _ => Response::empty(202),
        }
    });
    // #5119, 2026-12-29: allow healthy discovery ten seconds, then expire only its next page.
    let http = HttpTransport::new(&script.url("/mcp"), quiet())
        .start_before(std::time::Instant::now() + Duration::from_secs(10));
    let replies = http.take_inbound().unwrap();
    http.send(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}))
        .unwrap();
    replies.recv_timeout(Duration::from_secs(60)).unwrap();
    http.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
        .unwrap();
    http.send(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":null}))
        .unwrap();
    let page = replies.recv_timeout(Duration::from_secs(60)).unwrap();
    assert_eq!(page["result"]["nextCursor"], "more");
    let http = http.start_before(std::time::Instant::now());
    let next = http.send(&json!({"jsonrpc":"2.0","id":3,"method":"tools/list",
        "params":{"cursor":page["result"]["nextCursor"]}}));
    assert!(matches!(next, Err(McpError::Timeout { .. })));
    assert_eq!(script.count("POST"), 3);
}

#[test]
fn pagination_follows_next_cursor() {
    let script = Script::start(|req| {
        let body = req.json();
        let id = &body["id"];
        match body["method"].as_str() {
            Some("initialize") => Response::json(200, &init_result(id)),
            Some("tools/list") => {
                let page = if body["params"]["cursor"] == "c2" {
                    json!({"tools":[{"name":"b","inputSchema":{}}]})
                } else {
                    json!({"tools":[{"name":"a","inputSchema":{}}],"nextCursor":"c2"})
                };
                Response::json(200, &json!({"jsonrpc":"2.0","id":id,"result":page}))
            }
            _ => Response::empty(202),
        }
    });
    let client = connect(&script.url("/mcp"), quiet()).unwrap();
    let names: Vec<_> = client
        .list_tools()
        .unwrap()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(names, ["a", "b"]);
}

#[test]
fn listener_resumes_with_last_event_id() {
    let gets = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&gets);
    let script = Script::start(move |req| {
        if req.method == "GET" {
            return match counter.fetch_add(1, Ordering::SeqCst) {
                0 => Response::sse(&[
                    "id: 1\nretry: 10\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/resources/list_changed\"}\n\n",
                ]),
                1 => Response::sse(&[
                    "id: 2\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/prompts/list_changed\"}\n\n",
                ]),
                _ => Response::empty(405),
            };
        }
        let body = req.json();
        let id = &body["id"];
        match body["method"].as_str() {
            Some("initialize") => Response::json(200, &init_result(id)),
            Some(m) if body.get("id").is_some() && m.ends_with("/list") => Response::json(
                200,
                &json!({"jsonrpc":"2.0","id":id,"result":{"resources":[],"prompts":[]}}),
            ),
            _ => Response::empty(202),
        }
    });
    let client = connect(&script.url("/mcp"), HttpTransportOptions::default()).unwrap();
    let events = client.events();
    let mut got = Vec::new();
    while got.len() < 2 {
        got.push(events.recv_timeout(Duration::from_secs(60)).unwrap());
    }
    assert_eq!(
        got,
        [ClientEvent::ResourcesChanged, ClientEvent::PromptsChanged]
    );
    script.with_requests(|reqs| {
        let get_reqs: Vec<_> = reqs.iter().filter(|r| r.method == "GET").collect();
        assert_eq!(get_reqs[0].header("last-event-id"), None);
        assert_eq!(get_reqs[1].header("last-event-id"), Some("1"));
    });
}

/// A server that lists no tools, gives out the session `sess1`, and answers GET as `get` says for
/// the n-th one.
fn streaming(get: impl Fn(usize) -> Response + Send + Sync + 'static) -> Script {
    let gets = AtomicUsize::new(0);
    Script::start(move |req| {
        if req.method == "GET" {
            return get(gets.fetch_add(1, Ordering::SeqCst));
        }
        let body = req.json();
        let id = &body["id"];
        match body["method"].as_str() {
            Some("initialize") => {
                Response::json(200, &init_result(id)).header("Mcp-Session-Id", "sess1")
            }
            Some("tools/list") => {
                Response::json(200, &json!({"jsonrpc":"2.0","id":id,"result":{"tools":[]}}))
            }
            Some("tools/call") => Response::empty(404),
            _ => Response::empty(202),
        }
    })
}

#[test]
fn a_lost_message_stream_is_tried_until_it_is_back_and_the_tools_read_again() {
    // Lost after it had opened, whatever the server or its proxy answers then, and before, by an error
    // that says nothing of whether it is offered, or by an answer that may be a proxy's. 0 is no HTTP
    // status, so that answer can't be read.
    for first_answer in [
        None,
        Some(0),
        Some(429),
        Some(500),
        Some(520),
        Some(404),
        Some(200),
    ] {
        let opened_before = first_answer.is_none();
        let deaf = !matches!(first_answer, Some(404 | 200));
        let (back, refused) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
        );
        let (is_back, count) = (Arc::clone(&back), Arc::clone(&refused));
        let script = streaming(move |n| {
            if n == 0 && opened_before {
                return Response::sse(&["retry: 10\n\n"]);
            }
            if is_back.load(Ordering::SeqCst) {
                return Response::sse(&[
                    "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/resources/list_changed\"}\n\n",
                ]);
            }
            count.fetch_add(1, Ordering::SeqCst);
            match n % 3 {
                1 if opened_before => Response::empty(405),
                2 if opened_before => Response::json(200, &json!({"maintenance": true})),
                _ => Response::empty(first_answer.unwrap_or(503)),
            }
        });
        let client = connect(&script.url("/mcp"), HttpTransportOptions::default()).unwrap();
        let events = client.events();
        let outage = if opened_before { 6 } else { 1 };
        let deadline = Instant::now() + Duration::from_secs(20);
        while refused.load(Ordering::SeqCst) < outage || client.deaf() != deaf {
            assert!(Instant::now() < deadline, "the stream was given up");
            std::thread::sleep(Duration::from_millis(5));
        }
        let limit = Duration::from_secs(20);
        client.read_tools(&CancelToken::new(), limit).unwrap();
        assert!(client.known_tools().is_some());
        back.store(true, Ordering::SeqCst);
        let event = events.recv_timeout(limit).unwrap();
        assert_eq!(event, ClientEvent::ResourcesChanged);
        // A change may have been announced before it opened again.
        assert!(client.known_tools().is_none());
    }
}

#[test]
fn a_server_that_turns_out_to_offer_no_message_stream_has_its_tools_read_once_more() {
    let script = streaming(|n| Response::empty(if n == 0 { 503 } else { 405 }));
    let client = connect(&script.url("/mcp"), HttpTransportOptions::default()).unwrap();
    let wait = |deaf: bool| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while client.deaf() != deaf {
            assert!(Instant::now() < deadline, "still deaf: {}", !deaf);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    wait(true);
    client.tools().unwrap();
    wait(false);
    // They may have changed since.
    assert!(client.known_tools().is_none());
    client.tools().unwrap();
    assert!(client.known_tools().is_some());
}

#[test]
fn a_server_that_keeps_announcing_changes_is_asked_for_its_tools_once_until_they_are_used() {
    let script = streaming(|_| {
        Response::sse(&[
            "retry: 10\n\n",
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n",
        ])
    });
    let client = connect(&script.url("/mcp"), HttpTransportOptions::default()).unwrap();
    let events = client.events();
    client.tools().unwrap();
    for _ in 0..20 {
        let event = events.recv_timeout(Duration::from_secs(20)).unwrap();
        assert_eq!(event, ClientEvent::ToolsChanged);
    }
    let requests = script.requests.lock().unwrap();
    let lists = requests
        .iter()
        .filter(|r| r.method == "POST" && r.json()["method"] == "tools/list")
        .count();
    // One for each announcement would be 20.
    assert!((1..=3).contains(&lists), "asked {lists} times");
}

#[test]
fn a_client_that_keeps_to_one_session_is_gone_when_the_server_ends_it() {
    let script = streaming(|_| Response::empty(405));
    let options = ClientOptions {
        renew_sessions: false,
        ..ClientOptions::default()
    };
    let transport = HttpTransport::new(&script.url("/mcp"), quiet());
    let client = Client::connect(Box::new(transport), Arc::new(DefaultHandler), options).unwrap();
    assert_eq!(client.gone(), None);
    for _ in 0..2 {
        let error = client.call_tool("build", json!({})).unwrap_err();
        assert!(matches!(error, McpError::SessionExpired), "{error}");
        assert_eq!(client.gone().as_deref(), Some(ouro_mcp::SESSION_ENDED));
    }
    client.close();
    script.with_requests(|reqs| {
        let asked = |method: &str| reqs.iter().filter(|r| r.body.contains(method)).count();
        assert_eq!(asked("\"initialize\""), 1);
        let calls = reqs.iter().filter(|r| r.body.contains("tools/call"));
        assert!(
            calls
                .into_iter()
                .all(|r| r.header("mcp-session-id") == Some("sess1"))
        );
    });
}

struct Rotating {
    refreshes: AtomicUsize,
    can_refresh: bool,
}

impl BearerSource for Rotating {
    fn token(&self) -> ouro_mcp::Result<Option<String>> {
        let refreshed = self.refreshes.load(Ordering::SeqCst) > 0 && self.can_refresh;
        Ok(Some(if refreshed { "new" } else { "old" }.into()))
    }

    fn refresh(&self) -> ouro_mcp::Result<Option<String>> {
        self.refreshes.fetch_add(1, Ordering::SeqCst);
        Ok(self.can_refresh.then(|| "new".to_string()))
    }
}

fn protected_script() -> Script {
    Script::start(|req| {
        if req.header("authorization") != Some("Bearer new") {
            return Response::empty(401).header(
                "WWW-Authenticate",
                "Bearer resource_metadata=\"http://127.0.0.1/.well-known/oauth-protected-resource\"",
            );
        }
        let body = req.json();
        match body["method"].as_str() {
            Some("initialize") => Response::json(200, &init_result(&body["id"])),
            _ => Response::empty(202),
        }
    })
}

#[test]
fn unauthorized_refreshes_once_then_retries() {
    let script = protected_script();
    let auth = Arc::new(Rotating {
        refreshes: AtomicUsize::new(0),
        can_refresh: true,
    });
    let options = HttpTransportOptions {
        auth: Some(Arc::clone(&auth) as Arc<dyn BearerSource>),
        ..quiet()
    };
    connect(&script.url("/mcp"), options).unwrap();
    assert_eq!(auth.refreshes.load(Ordering::SeqCst), 1);
    script.with_requests(|reqs| {
        assert_eq!(reqs[0].header("authorization"), Some("Bearer old"));
        assert_eq!(reqs[1].header("authorization"), Some("Bearer new"));
    });
}

#[test]
fn unauthorized_without_refresh_surfaces_challenge() {
    let script = protected_script();
    let auth = Arc::new(Rotating {
        refreshes: AtomicUsize::new(0),
        can_refresh: false,
    });
    let options = HttpTransportOptions {
        auth: Some(auth as Arc<dyn BearerSource>),
        ..quiet()
    };
    let err = connect(&script.url("/mcp"), options).err().unwrap();
    let McpError::Unauthorized { www_authenticate } = err else {
        panic!("expected Unauthorized, got {err:?}");
    };
    assert!(www_authenticate.unwrap().contains("resource_metadata"));
}

#[test]
fn loopback_http_server_enforces_bearer_token_and_serves_composed_views() {
    use ouro_mcp::{
        APPROVALS_VIEW_URI, DEFAULT_MAX_BODY, McpServer, OBLIGATIONS_VIEW_URI, OuroBackend,
        SENSES_VIEW_URI, STATUS_VIEW_URI, TurnDriver,
    };

    struct StaticDriver;
    impl TurnDriver for StaticDriver {
        fn status(&self) -> Value {
            json!({"ready": true, "agent": "test"})
        }
        fn search(&self, q: &str) -> Value {
            json!({"query": q, "matches": []})
        }
        fn delegate(&self, t: &str) -> Value {
            json!({"task": t, "status": "completed"})
        }
    }

    struct FixedBearer(String);
    impl BearerSource for FixedBearer {
        fn token(&self) -> ouro_mcp::Result<Option<String>> {
            Ok(Some(self.0.clone()))
        }
        fn refresh(&self) -> ouro_mcp::Result<Option<String>> {
            Ok(None)
        }
    }

    let server = McpServer::new(Arc::new(OuroBackend::new(StaticDriver)));
    let http = HttpServer::bind_with_auth(
        "127.0.0.1:0",
        server,
        Some("secret-loopback-token".into()),
        DEFAULT_MAX_BODY,
    )
    .unwrap();

    // Unauthenticated connect fails with Unauthorized.
    let unauth = connect(&http.url(), quiet());
    assert!(matches!(unauth.err(), Some(McpError::Unauthorized { .. })));

    // Wrong token fails with Unauthorized.
    let bad = connect(
        &http.url(),
        HttpTransportOptions {
            auth: Some(Arc::new(FixedBearer("wrong".into()))),
            ..quiet()
        },
    );
    assert!(matches!(bad.err(), Some(McpError::Unauthorized { .. })));

    // Right token succeeds, lists all 4 ui:// views, and returns structuredContent.ouro!
    let client = connect(
        &http.url(),
        HttpTransportOptions {
            auth: Some(Arc::new(FixedBearer("secret-loopback-token".into()))),
            ..quiet()
        },
    )
    .unwrap();
    let resources = client.list_resources().unwrap();
    let uris: Vec<&str> = resources.iter().map(|r| r.uri.as_str()).collect();
    for expected in [
        STATUS_VIEW_URI,
        APPROVALS_VIEW_URI,
        OBLIGATIONS_VIEW_URI,
        SENSES_VIEW_URI,
    ] {
        assert!(uris.contains(&expected), "missing {expected} in {uris:?}");
    }
    let res = client.call_tool("ouro_status", json!({})).unwrap();
    let sc = res.structured_content.unwrap();
    assert_eq!(sc["ouro"]["version"], "1");
    assert_eq!(sc["ouro"]["tree"]["component"], "Card");
}

struct Raw {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Raw {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn raw(addr: &str, request: &str) -> Raw {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    s.write_all(request.as_bytes()).unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    let text = String::from_utf8_lossy(&out).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let status = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Raw {
        status,
        headers,
        body: body.to_string(),
    }
}

fn post(addr: &str, extra: &str, body: &str) -> Raw {
    raw(
        addr,
        &format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    )
}

const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;

fn bind() -> (HttpServer, String) {
    let srv = HttpServer::bind("127.0.0.1:0", server(TestBackend::new())).unwrap();
    let addr = srv.local_addr().to_string();
    (srv, addr)
}

#[test]
fn http_server_rejects_non_loopback_bind_and_bad_origin() {
    assert!(HttpServer::bind("0.0.0.0:0", server(TestBackend::new())).is_err());
    let (_srv, addr) = bind();
    let evil = post(
        &addr,
        "Origin: http://evil.example\r\nAccept: application/json\r\n",
        INIT,
    );
    assert_eq!(evil.status, 403);
    let local = post(
        &addr,
        "Origin: http://localhost:3000\r\nAccept: application/json\r\n",
        INIT,
    );
    assert_eq!(local.status, 200);
    let rebind = raw(
        &addr,
        &format!(
            "POST /mcp HTTP/1.1\r\nHost: evil.example\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{INIT}",
            INIT.len()
        ),
    );
    assert_eq!(rebind.status, 403);
}

#[test]
fn http_server_session_lifecycle_and_method_rules() {
    let (_srv, addr) = bind();
    let init = post(
        &addr,
        "Accept: application/json, text/event-stream\r\n",
        INIT,
    );
    assert_eq!(init.status, 200);
    assert!(
        init.header("content-type")
            .unwrap()
            .starts_with("application/json")
    );
    let sid = init.header("mcp-session-id").unwrap().to_string();
    let v: Value = serde_json::from_str(&init.body).unwrap();
    assert_eq!(v["result"]["serverInfo"]["name"], "test-server");

    let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
    let hdr = format!("Mcp-Session-Id: {sid}\r\nMCP-Protocol-Version: 2025-11-25\r\n");
    assert_eq!(post(&addr, "", list).status, 400);
    assert_eq!(post(&addr, "Mcp-Session-Id: nope\r\n", list).status, 404);
    let ok = post(&addr, &hdr, list);
    assert_eq!(ok.status, 200);
    assert!(ok.body.contains("echo"));
    let note = post(
        &addr,
        &hdr,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    );
    assert_eq!(note.status, 202);

    let sse = post(&addr, &format!("{hdr}Accept: text/event-stream\r\n"), list);
    assert!(
        sse.header("content-type")
            .unwrap()
            .starts_with("text/event-stream")
    );
    assert!(sse.body.contains("data: {"));

    let get = raw(
        &addr,
        &format!("GET /mcp HTTP/1.1\r\nHost: {addr}\r\n{hdr}\r\n"),
    );
    assert_eq!(get.status, 405);
    let other = raw(
        &addr,
        &format!("GET /elsewhere HTTP/1.1\r\nHost: {addr}\r\n\r\n"),
    );
    assert_eq!(other.status, 404);
    let bad_json = post(&addr, &hdr, "{not json");
    assert!(bad_json.body.contains("-32700"));
    let batch = post(&addr, &hdr, "[]");
    assert_eq!(batch.status, 400);

    let del = raw(
        &addr,
        &format!("DELETE /mcp HTTP/1.1\r\nHost: {addr}\r\n{hdr}\r\n"),
    );
    assert_eq!(del.status, 204);
    assert_eq!(post(&addr, &hdr, list).status, 404);
}

#[test]
fn http_server_enforces_body_cap_and_reads_chunked_bodies() {
    let srv = HttpServer::bind_with_limit("127.0.0.1:0", server(TestBackend::new()), 1024).unwrap();
    let addr = srv.local_addr().to_string();
    let huge = format!("{{\"pad\":\"{}\"}}", "x".repeat(5000));
    assert_eq!(post(&addr, "", &huge).status, 413);

    let (a, b) = INIT.split_at(40);
    let chunked = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n",
        a.len(),
        b.len()
    );
    let r = raw(&addr, &chunked);
    assert_eq!(r.status, 200);
    assert!(r.body.contains("2025-11-25"));

    let wrong_type = raw(
        &addr,
        &format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\n{{}}"
        ),
    );
    assert_eq!(wrong_type.status, 415);
}

#[test]
fn client_talks_to_http_server_end_to_end() {
    let backend = TestBackend::new();
    let srv = HttpServer::bind("127.0.0.1:0", server(Arc::clone(&backend))).unwrap();
    let client = connect(&srv.url(), HttpTransportOptions::default()).unwrap();
    assert_eq!(
        client
            .call_tool("echo", json!({"text": "over http"}))
            .unwrap()
            .text(),
        "over http"
    );
    let events = client.events();
    backend.change_tx.send(ouro_mcp::ChangeKind::Tools).unwrap();
    // The server cannot push without a GET stream (405), so no event is expected; the client must stay healthy.
    assert!(events.recv_timeout(Duration::from_millis(200)).is_err());
    client.ping().unwrap();
    client.close();
}

/// Sends a request with a body over the limit, all of it, then reads to the end of the reply.
fn send_too_much(addr: std::net::SocketAddr) -> std::io::Result<String> {
    let mut caller = TcpStream::connect(addr)?;
    caller.set_read_timeout(Some(Duration::from_secs(30)))?;
    let body = vec![b'x'; 8 * 1024 * 1024];
    let length = body.len();
    write!(
        caller,
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {length}\r\n\r\n"
    )?;
    caller.write_all(&body)?;
    let mut reply = String::new();
    caller.read_to_string(&mut reply)?;
    Ok(reply)
}

#[test]
fn a_caller_that_sends_too_much_reads_the_refusal_and_then_the_end() {
    let (server, _) = bind();
    let reply = send_too_much(server.local_addr()).unwrap();
    assert!(reply.starts_with("HTTP/1.1 413 "), "{reply}");
    assert!(reply.ends_with("\r\n\r\n"), "{reply}");
}

#[test]
fn a_caller_past_the_connection_limit_reads_the_refusal_and_then_the_end() {
    let (server, _) = bind();
    let addr = server.local_addr();
    let _served: Vec<_> = (0..64).map(|_| TcpStream::connect(addr).unwrap()).collect();
    let reply = send_too_much(addr).unwrap();
    assert!(reply.starts_with("HTTP/1.1 503 "), "{reply}");
    assert!(reply.ends_with("\r\n\r\n"), "{reply}");
}
