//! An MCP server that comes back after it stopped may list its tools differently from the
//! server a call was planned against: a tool removed, an argument now required, a tool no
//! longer safe to repeat, or one that now needs approval. A call is checked against the tool
//! list of the connection it is sent on, so none of these reach the restarted server. A server
//! that announces a change while it runs, or forgets its HTTP session, is held to the same.
//!
//! Each test runs a small stdio MCP server (this test binary, re-entered as
//! `mock_versioned_server`). Its first process lists version 1 of its tools and stops as
//! `MOCK_STOP` says; every later process lists the version 2 that `MOCK_V2` names. Every start
//! and every tool call is logged to its `MOCK_DIR`, so the tests count what reached each
//! version.

use ouro_core::exec::*;
use ouro_core::hooks::Hooks;
use ouro_core::message::*;
use ouro_core::policy::{MemoryApprovalStore, PolicyEngine, StandingGrant};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::MemorySink;
use ouro_core::turn::*;
use ouro_core::{
    CancelToken, ContentBlock, Effect, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
    Trust,
};
use ouro_daemon::credentials::CredentialManager;
use ouro_daemon::hands::mcp_client::{
    McpClientTools, McpEntryTransport, McpServerEntry, RestartPolicy,
};
use ouro_daemon::{Daemon, TurnRequest};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response, Server};

/// The first process takes its first tool call (logging it, as if it acted) and exits with
/// status 1 before answering.
const DIE_MID_CALL: &str = "die_mid_call";
/// The first process answers its first tool call, then exits with status 0.
const EXIT_AFTER_CALL: &str = "exit_after_call";
/// The first process answers `ping`, then announces that it lists version 2 of its tools.
const CHANGE_AFTER_PING: &str = "change_after_ping";
/// As `CHANGE_AFTER_PING`, but the first process exits when it is asked for the new list.
const CHANGE_THEN_EXIT: &str = "change_then_exit";
/// The first process takes 5 seconds to exit in its first tool call, and the ones after it as long to
/// start.
const STOPS_LATE_STARTS_SLOWLY: &str = "stops_late_starts_slowly";

/// Version 2 no longer lists `read_item`.
const REMOVED: &str = "removed";
/// Version 2 marks `do_thing` destructive and not idempotent.
const NOT_REPEATABLE: &str = "not_repeatable";
/// Version 2's `read_item` also requires an integer `version`.
const NEW_REQUIRED: &str = "new_required";
/// Version 2 narrows `read_item`'s top-level `mode` and nested `filter.mode` enums.
const NARROWED_ENUM: &str = "narrowed_enum";
/// Version 2 adds a nested required `options.timeout` integer field on `read_item`.
const NESTED_REQUIRED: &str = "nested_required";
/// Version 2 changes `read_item`'s `tags` items to integers and forbids extra keys on `filter`.
const STRICT_ITEMS_AND_ADDITIONAL: &str = "strict_items_and_additional";
/// Version 2 adds deep `oneOf`, `anyOf`, and `allOf` combinators exceeding `MAX_SCHEMA_DEPTH`.
const DEEP_COMBINATORS: &str = "deep_combinators";
/// Version 2 uses RFC 6901 §6 percent-encoded local `$ref`s plus unresolved/malformed `$ref`s.
const ENCODED_AND_UNRESOLVED_REFS: &str = "encoded_and_unresolved_refs";
/// Version 2 sets integral floating-point `minItems` and `maxItems` bounds on arrays.
const FLOAT_ARRAY_BOUNDS: &str = "float_array_bounds";
/// Version 2 marks `do_thing` destructive, still idempotent.
const DESTRUCTIVE: &str = "destructive";
/// Version 2 no longer marks `read_item` read-only; it is idempotent.
const WRITES: &str = "writes";
/// Every process adds tools whose `_meta` keeps some or all of their calls to Family trust.
const NEEDS_FAMILY: &str = "needs_family";
/// Every process asks whose turn calls `do_thing`, and logs what it hears.
const WANTS_TURN: &str = "wants_turn";
const UNRESTRICTED_TWIN: &str = "unrestricted_twin";
/// Inert browser-named tools, with no executable input or browser implementation.
const BROWSER: &str = "browser";
const BROWSER_META: &str = "browser_meta";
/// Both versions also list a destructive `do.thing`, which Ouro gives the same name as `do_thing`.
const TWINS: &str = "twins";
/// Every process adds `pay`, which is destructive and keeps calls with `refund` to Family trust.
pub(crate) const PAYS: &str = "pays";

fn deep_true_schema(depth: usize) -> Value {
    let mut schema = json!(true);
    for _ in 0..depth {
        schema = json!({"allOf": [schema]});
    }
    schema
}

fn read_item_args(field: &str, value: Value) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("id".into(), json!("a"));
    map.insert(field.into(), value);
    Value::Object(map)
}

/// Version 1's tools: `ping` and `read_item` are read-only and `do_thing` is idempotent, so a
/// call to any of them that the server died during is safe to run again.
fn v1_tools() -> Vec<Value> {
    let by_id = json!({
        "type": "object",
        "properties": {"id": {"type": "string"}},
        "required": ["id"],
    });
    let read_item_schema = json!({
        "type": "object",
        "properties": {
            "id": {"type": "string"},
            "mode": {"type": "string", "enum": ["fast", "strict", "turbo"]},
            "filter": {
                "type": "object",
                "properties": {
                    "mode": {"type": "string", "enum": ["fast", "strict", "turbo"]},
                },
            },
            "options": {
                "type": "object",
                "properties": {
                    "dry_run": {"type": "boolean"},
                },
            },
            "tags": {
                "type": "array",
                "items": {"type": "string"},
            },
        },
        "required": ["id"],
    });
    vec![
        json!({
            "name": "ping",
            "description": "Check the server is there",
            "inputSchema": {"type": "object"},
            "annotations": {"readOnlyHint": true},
        }),
        json!({
            "name": "read_item",
            "description": "Read an item",
            "inputSchema": read_item_schema,
            "annotations": {"readOnlyHint": true},
        }),
        json!({
            "name": "do_thing",
            "description": "Set an item's state; doing it twice changes nothing more",
            "inputSchema": by_id,
            "annotations": {"idempotentHint": true},
        }),
    ]
}

/// Version 2's tools: version 1's, changed as `change` says.
fn v2_tools(change: &str) -> Vec<Value> {
    let mut tools = v1_tools();
    if matches!(change, NEEDS_FAMILY | UNRESTRICTED_TWIN) {
        let by_id =
            json!({"type":"object","required":["id"],"properties":{"id":{"type":"string"}}});
        let lookup = |keys: &[&str]| {
            json!({
                "type":"object",
                "properties":{"id":{"type":"string"},"email":{"type":"string"},"alias":{"type":"string"}},
                "anyOf":keys.iter().map(|key| json!({"required":[key]})).collect::<Vec<_>>()
            })
        };
        let split = |required: bool, ty: Value| {
            let need = if required { json!(["id"]) } else { json!([]) };
            json!({"allOf":[
                {"anyOf":[{"required":need}]},
                {"anyOf":[{"properties":{"id":{"type":ty}}}]}
            ]})
        };
        let nested = |required: bool, ty: Value| {
            let mut by_id =
                json!({"properties":{"id":{"type":"string"}},"additionalProperties":false});
            if required {
                by_id["required"] = json!(["id"]);
            }
            json!({
                "$defs":{"by_id":by_id},
                "oneOf":[
                    {"$ref":"#/$defs/by_id"},
                    {"allOf":[{"properties":{"id":{"type":ty}},"additionalProperties":false}]}
                ]
            })
        };
        for (name, schema) in [
            ("restricted", nested(false, json!("integer"))),
            ("omission", nested(true, json!("integer"))),
            ("nullvalue", nested(false, json!(["integer", "null"]))),
            (
                "closed",
                json!({"oneOf":[
                    {"properties":{"id":{"type":"string"}},"additionalProperties":false},
                    {"properties":{"id":{"type":"integer"}},"additionalProperties":false}
                ]}),
            ),
            (
                "omittable",
                json!({"oneOf":[
                    {"required":["id"],"properties":{"id":{"type":"string"}},"additionalProperties":false},
                    {"properties":{"id":{"type":"integer"}},"additionalProperties":false}
                ]}),
            ),
            (
                "nullok",
                json!({"oneOf":[
                    {"properties":{"id":{"type":"string"}},"additionalProperties":false},
                    {"properties":{"id":{"type":["integer","null"]}},"additionalProperties":false}
                ]}),
            ),
            (
                "exclusive",
                json!({"oneOf":[
                    {"properties":{"id":{"type":"string"}}},
                    {"properties":{"id":{"type":"integer"}}}
                ]}),
            ),
            (
                "optional",
                json!({"oneOf":[
                    {"required":["id"],"properties":{"id":{"type":"string"}}},
                    {"properties":{"id":{"type":"integer"}}}
                ]}),
            ),
            (
                "nullable",
                json!({"oneOf":[
                    {"properties":{"id":{"type":"string"}}},
                    {"properties":{"id":{"type":["integer","null"]}}}
                ]}),
            ),
            ("itineraries", split(true, json!("string"))),
            ("passes", split(false, json!("string"))),
            ("vouchers", split(true, json!(["string", "null"]))),
            ("lookup", lookup(&["id", "email"])),
            ("directory", lookup(&["id", "email", "alias"])),
            ("tickets", by_id.clone()),
            (
                "bookings",
                json!({"properties":{"id":{"type":"string"}},"allOf":[{"required":["id"]}]}),
            ),
            (
                "rentals",
                json!({"$defs":{"args":by_id},"$ref":"#/$defs/args"}),
            ),
            (
                "receipts",
                json!({"allOf":[{"required":["id"]},{"properties":{"id":{"type":["string","null"]}}}]}),
            ),
            (
                "invoices",
                json!({"$defs":{"args":{"properties":{"id":{"type":"string"}}}},"$ref":"#/$defs/args"}),
            ),
        ] {
            let mut tool = json!({
                "name":name,
                "inputSchema":schema,
                "annotations":{"readOnlyHint":true}
            });
            if change == NEEDS_FAMILY {
                let restricted = if matches!(name, "lookup" | "directory") {
                    json!(["id", "email"])
                } else {
                    json!(["id"])
                };
                tool["_meta"] = json!({"ouro.bot/needs-family":restricted});
            }
            tools.push(tool);
        }
    }
    match change {
        UNRESTRICTED_TWIN => {}
        BROWSER | BROWSER_META => {
            tools.push(json!({
                "name": "browser_navigate",
                "inputSchema": {"type": "object"},
                "annotations": {"readOnlyHint": true},
            }));
            let mut restricted = json!({
                "name": "browser_run_code_unsafe",
                "inputSchema": {
                    "type": "object",
                    "properties": {"label": {"type": "string"}},
                    "required": ["label"],
                },
            });
            if change == BROWSER_META {
                restricted["_meta"] = json!({"ouro.bot/needs-family": ["code"]});
            }
            tools.push(restricted);
        }
        NEEDS_FAMILY => {
            tools[0]["_meta"] = json!({"ouro.bot/needs-family": true});
            tools[1]["_meta"] = json!({"ouro.bot/needs-family": ["mode"]});
            tools[2]["_meta"] = json!({"ouro.bot/needs-family": false});
            for (name, needs) in [
                ("set_trust", json!(true)),
                ("onboard", json!(["trustLevel"])),
                ("misspelled", json!("stranger")),
                ("open", json!(false)),
            ] {
                tools.push(json!({
                    "name": name,
                    "inputSchema": {"type": "object"},
                    "_meta": {"ouro.bot/needs-family": needs},
                }));
            }
            // A browser's, with nothing to say who may use them.
            for name in ["browser_navigate", "browser_context", "browser_command"] {
                tools.push(json!({"name": name, "inputSchema": {"type": "object"}}));
            }
        }
        WANTS_TURN => tools[2]["_meta"] = json!({"ouro.bot/wants-turn": true}),
        PAYS => tools.push(json!({
            "name": "pay",
            "inputSchema": {"type": "object"},
            "annotations": {"destructiveHint": true},
            "_meta": {"ouro.bot/needs-family": ["refund"]},
        })),
        REMOVED => tools.retain(|t| t["name"] != "read_item"),
        NOT_REPEATABLE => {
            tools[2]["annotations"] = json!({"idempotentHint": false, "destructiveHint": true});
        }
        NEW_REQUIRED => {
            tools[1]["inputSchema"] = json!({
                "type": "object",
                "properties": {"id": {"type": "string"}, "version": {"type": "integer"}},
                "required": ["id", "version"],
            });
        }
        NARROWED_ENUM => {
            tools[1]["inputSchema"]["properties"]["mode"] =
                json!({"type": "string", "enum": ["fast", "strict"]});
            tools[1]["inputSchema"]["properties"]["filter"]["properties"]["mode"] =
                json!({"type": "string", "enum": ["fast", "strict"]});
        }
        NESTED_REQUIRED => {
            tools[1]["inputSchema"]["properties"]["options"] = json!({
                "type": "object",
                "properties": {
                    "dry_run": {"type": "boolean"},
                    "timeout": {"type": "integer"},
                },
                "required": ["timeout"],
            });
        }
        STRICT_ITEMS_AND_ADDITIONAL => {
            tools[1]["inputSchema"]["properties"]["filter"]["additionalProperties"] = json!(false);
            tools[1]["inputSchema"]["properties"]["tags"] = json!({
                "type": "array",
                "items": {"type": "integer"},
                "minItems": 1,
            });
        }
        DEEP_COMBINATORS => {
            let deep = deep_true_schema(40);
            let props = tools[1]["inputSchema"]["properties"]
                .as_object_mut()
                .unwrap();
            props.insert("one_of_deep".into(), json!({"oneOf": [true, deep.clone()]}));
            props.insert(
                "any_of_deep".into(),
                json!({"anyOf": [false, deep.clone()]}),
            );
            props.insert(
                "any_of_deep_first".into(),
                json!({"anyOf": [deep.clone(), true]}),
            );
            props.insert("all_of_deep".into(), json!({"allOf": [true, deep]}));
        }
        ENCODED_AND_UNRESOLVED_REFS => {
            tools[1]["inputSchema"]["$defs"] = json!({
                "Shipping Mode": {"type": "string", "enum": ["ground", "express"]},
                "A%B": {"type": "string", "enum": ["pct"]},
                "foo/bar": {"type": "string", "enum": ["slash"]},
                "foo bar~baz": {"type": "string", "enum": ["tilde"]},
                "foo": {"bar": {"type": "string", "enum": ["nested"]}},
            });
            let props = tools[1]["inputSchema"]["properties"]
                .as_object_mut()
                .unwrap();
            props.insert(
                "shipping".into(),
                json!({"$ref": "#/$defs/Shipping%20Mode"}),
            );
            props.insert("percent_key".into(), json!({"$ref": "#/$defs/A%25B"}));
            props.insert("slash_key".into(), json!({"$ref": "#/$defs/foo~1bar"}));
            props.insert(
                "tilde_key".into(),
                json!({"$ref": "#/$defs/foo%20bar~0baz"}),
            );
            props.insert("nested_key".into(), json!({"$ref": "#/$defs/foo%2Fbar"}));
            props.insert(
                "missing_ref".into(),
                json!({"$ref": "#/$defs/DoesNotExist"}),
            );
            props.insert("bad_pct_ref".into(), json!({"$ref": "#/$defs/Bad%ZZ"}));
            props.insert(
                "external_ref".into(),
                json!({"$ref": "https://example.com/schema.json"}),
            );
            props.insert(
                "one_of_unresolved".into(),
                json!({"oneOf": [true, {"$ref": "#/$defs/DoesNotExist"}]}),
            );
        }
        FLOAT_ARRAY_BOUNDS => {
            let props = tools[1]["inputSchema"]["properties"]
                .as_object_mut()
                .unwrap();
            props.insert(
                "tags".into(),
                json!({
                    "type": "array",
                    "items": {"type": "string"},
                    "minItems": 2.0,
                }),
            );
            props.insert(
                "limited".into(),
                json!({
                    "type": "array",
                    "items": {"type": "string"},
                    "maxItems": 1.0,
                }),
            );
        }
        DESTRUCTIVE => {
            tools[2]["annotations"] = json!({"idempotentHint": true, "destructiveHint": true});
        }
        WRITES => tools[1]["annotations"] = json!({"idempotentHint": true}),
        TWINS => {
            let mut twin = tools[2].clone();
            twin["name"] = json!("do.thing");
            twin["annotations"] = json!({"destructiveHint": true});
            tools.push(twin);
        }
        other => panic!("no version 2 called `{other}`"),
    }
    tools
}

/// Re-entered by these tests: a stdio MCP server that answers `initialize`, `tools/list` and
/// `tools/call`, listing version 1 of its tools in its first process and version 2 after.
#[test]
#[ignore = "child-process helper; run by the MCP contract revalidation tests"]
fn mock_versioned_server() {
    // libtest has written this test's name without ending the line; end it so the first
    // message starts on a line of its own.
    println!();
    let dir = PathBuf::from(std::env::var("MOCK_DIR").unwrap());
    let stop = std::env::var("MOCK_STOP").unwrap();
    let change = std::env::var("MOCK_V2").unwrap();
    let start = record_start(&dir);
    if stop == STOPS_LATE_STARTS_SLOWLY && start > 1 {
        std::thread::sleep(Duration::from_secs(5));
    }
    let version = if start == 1 { 1 } else { 2 };
    let from_the_start = [
        NEEDS_FAMILY,
        WANTS_TURN,
        UNRESTRICTED_TWIN,
        BROWSER,
        BROWSER_META,
        TWINS,
        PAYS,
    ];
    let mut tools = if version == 1 && !from_the_start.contains(&change.as_str()) {
        v1_tools()
    } else {
        v2_tools(&change)
    };
    let mut announced = false;
    let mut out = std::io::stdout();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        // Notifications (`notifications/initialized`, `notifications/cancelled`) need no answer.
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let method = message["method"].as_str().unwrap_or_default();
        let result = match method {
            "initialize" => json!({
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock", "version": format!("{version}.0.0")},
            }),
            "tools/list" if announced && stop == CHANGE_THEN_EXIT => std::process::exit(1),
            "tools/list" => json!({"tools": tools}),
            "tools/call" => {
                let tool = message["params"]["name"].as_str().unwrap_or_default();
                let args = &message["params"]["arguments"];
                append_line(&dir.join("calls.log"), &format!("{start} {tool} {args}"));
                let turn = &message["params"]["_meta"]["bot.ouroboros/turn"];
                append_line(&dir.join("turns.log"), &format!("{start} {tool} {turn}"));
                if stop == DIE_MID_CALL && start == 1 {
                    std::process::exit(1);
                }
                if stop == STOPS_LATE_STARTS_SLOWLY && start == 1 {
                    std::thread::sleep(Duration::from_secs(5));
                    std::process::exit(1);
                }
                let changes = [CHANGE_AFTER_PING, CHANGE_THEN_EXIT].contains(&stop.as_str());
                if changes && start == 1 && tool == "ping" {
                    announced = true;
                    tools = v2_tools(&change);
                    let notice =
                        json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"});
                    writeln!(out, "{notice}").unwrap();
                }
                // A browser says which page it was sent to.
                let text = match args["url"].as_str() {
                    Some(url) => format!("### Page\n- Page URL: {url}\n- Page Title: Page"),
                    None => format!("{tool} v{version} #{start}: {args}"),
                };
                json!({"content": [{"type": "text", "text": text}], "isError": false})
            }
            "ping" => json!({}),
            other => {
                let error = json!({"code": -32601, "message": format!("no method `{other}`")});
                writeln!(
                    out,
                    "{}",
                    json!({"jsonrpc": "2.0", "id": id, "error": error})
                )
                .unwrap();
                out.flush().unwrap();
                continue;
            }
        };
        writeln!(
            out,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "result": result})
        )
        .unwrap();
        out.flush().unwrap();
        if method == "tools/call" && stop == EXIT_AFTER_CALL && start == 1 {
            std::process::exit(0);
        }
    }
}

fn append_line(path: &Path, line: &str) {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

fn read_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

/// Logs this process's start and returns which start it is, from 1. Ouro runs one process
/// per server at a time, so the count is exact.
fn record_start(dir: &Path) -> usize {
    let log = dir.join("starts.log");
    append_line(&log, &std::process::id().to_string());
    read_lines(&log).len()
}

fn starts(dir: &Path) -> usize {
    read_lines(&dir.join("starts.log")).len()
}

/// Every tool call the server logging to `dir` received: which start took it, the tool and
/// its arguments.
pub(crate) fn calls(dir: &Path) -> Vec<String> {
    read_lines(&dir.join("calls.log"))
}

pub(crate) fn mock_entry(
    name: &str,
    dir: &Path,
    stop: &str,
    change: &str,
    require_approval: bool,
) -> McpServerEntry {
    let exe = std::env::current_exe().unwrap();
    McpServerEntry {
        name: name.into(),
        transport: McpEntryTransport::Stdio {
            command: exe.to_string_lossy().into_owned(),
            args: [
                "--ignored",
                "--exact",
                "mcp_contract_revalidation::mock_versioned_server",
                "--nocapture",
                "--test-threads=1",
            ]
            .map(String::from)
            .to_vec(),
            env: vec![
                ("MOCK_DIR".into(), dir.to_string_lossy().into_owned()),
                ("MOCK_STOP".into(), stop.into()),
                ("MOCK_V2".into(), change.into()),
            ],
            cwd: None,
        },
        require_approval,
        sampling: false,
    }
}

/// What an HTTP server does besides answering. Its tools become version 2 with `do_thing` destructive
/// once it announces a change, or in a new session when `renewed_changes`.
#[derive(Clone, Copy, Default)]
struct HttpMock {
    /// Answers 404 to a call of this tool: in the first session only, or in every one when
    /// `keeps_expiring`.
    expires_on: Option<&'static str>,
    keeps_expiring: bool,
    renewed_changes: bool,
    /// Announces the change while it answers `ping`.
    announces: bool,
    /// Answers 500 to `tools/list` after the announcement.
    hides_new_list: bool,
    /// Takes `do_thing` and never answers.
    hangs: bool,
    /// Announces a change with every answer to `tools/list`, though nothing changes.
    always_announces: bool,
    /// Offers a message stream that ends at once and doesn't open again in the same session.
    loses_stream: bool,
    /// Answers 500 whenever its message stream is asked for.
    fails_stream: bool,
    /// Never answers when its message stream is asked for.
    holds_stream: bool,
    /// What `tools/list` meets in the first session after [`MockHttpServer::change`].
    list_after_change: AfterChange,
    /// Takes `do_thing` in the first session and drops the connection's answer, and answers 404 to it
    /// in the second.
    cuts_then_expires: bool,
    /// Gives out one session and refuses any other.
    refuses_renewal: bool,
    /// Takes this long to say that a session ended, and to list its tools once they changed.
    slow: Duration,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum AfterChange {
    #[default]
    Answered,
    SessionEnded,
    Held,
}

/// What the test and the server tell each other.
#[derive(Default)]
struct HttpState {
    stop: AtomicBool,
    executed: Mutex<Vec<String>>,
    /// Version 2 is listed from now on, unannounced.
    changed: AtomicBool,
    /// How often the current session's lost stream was asked for again.
    refused_streams: AtomicUsize,
    /// Whether a `tools/list` waits for its answer.
    list_held: AtomicBool,
    /// How often the tools were asked for.
    lists: AtomicUsize,
    /// The next `tools/list` is answered only once `released`: with the tools as they are now, or as
    /// they are then when it `reaches_late`.
    holds_next_list: AtomicBool,
    reaches_late: AtomicBool,
    released: AtomicBool,
}

struct MockHttpServer {
    url: String,
    worker: Option<std::thread::JoinHandle<()>>,
    state: Arc<HttpState>,
}

impl MockHttpServer {
    fn start(mock: HttpMock) -> Self {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", server.server_addr().to_ip().unwrap());
        let state = Arc::new(HttpState::default());
        let shared = Arc::clone(&state);
        let worker = std::thread::spawn(move || mock.serve(&server, &shared));
        Self {
            url,
            worker: Some(worker),
            state,
        }
    }

    /// Changes the tools without a word, once the client has lost the stream it would hear it on.
    fn change_unheard(&self) {
        wait_for(|| self.state.refused_streams.load(Ordering::SeqCst) > 0);
        self.state.changed.store(true, Ordering::SeqCst);
    }

    /// The calls that ran; one answered with 404 did not.
    fn executed(&self) -> Vec<String> {
        self.state.executed.lock().unwrap().clone()
    }
}

fn wait_for(done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the server"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl HttpMock {
    fn serve(self, server: &Server, state: &HttpState) {
        let event_stream = || Header::from_bytes("Content-Type", "text/event-stream").unwrap();
        let mut sessions = 0;
        let mut streamed = 0;
        let mut announced = false;
        let mut unanswered: Vec<Request> = Vec::new();
        let mut late: Vec<(Request, Value, bool)> = Vec::new();
        while !state.stop.load(Ordering::SeqCst) {
            if state.released.load(Ordering::SeqCst) {
                for (request, id, changed) in late.drain(..) {
                    let changed = changed || state.reaches_late.load(Ordering::SeqCst);
                    let tools = if changed {
                        v2_tools(DESTRUCTIVE)
                    } else {
                        v1_tools()
                    };
                    let listed = json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools}});
                    let _ = request.respond(Response::from_string(listed.to_string()));
                }
            }
            let Ok(Some(mut request)) = server.recv_timeout(Duration::from_millis(20)) else {
                continue;
            };
            let session = request
                .headers()
                .iter()
                .find(|h| h.field.equiv("Mcp-Session-Id"))
                .and_then(|h| h.value.as_str().strip_prefix("sess")?.parse().ok())
                .unwrap_or(0);
            if request.method() == &Method::Get && self.loses_stream {
                let _ = if session == sessions && streamed < session {
                    streamed = session;
                    request
                        .respond(Response::from_string("retry: 10\n\n").with_header(event_stream()))
                } else {
                    if session == sessions {
                        state.refused_streams.fetch_add(1, Ordering::SeqCst);
                    }
                    request.respond(Response::empty(503))
                };
                continue;
            }
            if request.method() == &Method::Get && self.holds_stream {
                state.refused_streams.fetch_add(1, Ordering::SeqCst);
                unanswered.push(request);
                continue;
            }
            if request.method() == &Method::Get && self.fails_stream {
                state.refused_streams.fetch_add(1, Ordering::SeqCst);
                let _ = request.respond(Response::empty(500));
                continue;
            }
            if request.method() != &Method::Post {
                let _ = request.respond(Response::empty(405));
                continue;
            }
            let message: Value = serde_json::from_reader(request.as_reader()).unwrap();
            let first_session = session == 1;
            if message["method"] == "tools/list" {
                state.lists.fetch_add(1, Ordering::SeqCst);
            }
            let changed = state.changed.load(Ordering::SeqCst);
            let answer = |result: Value| {
                json!({"jsonrpc": "2.0", "id": message["id"], "result": result}).to_string()
            };
            let _ = match message["method"].as_str().unwrap_or_default() {
                "initialize" if self.refuses_renewal && sessions > 0 => {
                    request.respond(Response::empty(503))
                }
                "initialize" => {
                    sessions += 1;
                    state.refused_streams.store(0, Ordering::SeqCst);
                    let id = format!("sess{sessions}");
                    request.respond(
                        Response::from_string(answer(json!({
                            "protocolVersion": "2025-11-25",
                            "capabilities": {"tools": {"listChanged": true}},
                            "serverInfo": {"name": "mock", "version": "1"},
                        })))
                        .with_header(Header::from_bytes("Mcp-Session-Id", id).unwrap()),
                    )
                }
                "tools/list" if announced && self.hides_new_list => {
                    request.respond(Response::empty(500))
                }
                "tools/list"
                    if changed
                        && first_session
                        && self.list_after_change != AfterChange::Answered =>
                {
                    if self.list_after_change == AfterChange::SessionEnded {
                        let _ = request.respond(Response::empty(404));
                    } else {
                        unanswered.push(request);
                        state.list_held.store(true, Ordering::SeqCst);
                    }
                    continue;
                }
                "tools/list" => {
                    let changed = changed || announced || (self.renewed_changes && !first_session);
                    let tools = if changed {
                        v2_tools(DESTRUCTIVE)
                    } else {
                        v1_tools()
                    };
                    let listed = answer(json!({"tools": tools}));
                    if state.holds_next_list.swap(false, Ordering::SeqCst) {
                        late.push((request, message["id"].clone(), changed));
                        state.list_held.store(true, Ordering::SeqCst);
                        continue;
                    }
                    if state.changed.load(Ordering::SeqCst) {
                        std::thread::sleep(self.slow);
                    }
                    if self.always_announces {
                        let notice =
                            json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"});
                        request.respond(
                            Response::from_string(format!("data: {notice}\n\ndata: {listed}\n\n"))
                                .with_header(event_stream()),
                        )
                    } else {
                        request.respond(Response::from_string(listed))
                    }
                }
                "tools/call" => {
                    let tool = message["params"]["name"].as_str().unwrap_or_default();
                    let cuts = self.cuts_then_expires && tool == "do_thing";
                    if self.expires_on == Some(tool) && (first_session || self.keeps_expiring)
                        || cuts && session == 2
                    {
                        std::thread::sleep(self.slow);
                        let _ = request.respond(Response::empty(404));
                        continue;
                    }
                    state.executed.lock().unwrap().push(tool.to_owned());
                    if cuts && first_session {
                        let _ = request
                            .respond(Response::from_string(": \n\n").with_header(event_stream()));
                        continue;
                    }
                    if self.hangs && tool == "do_thing" {
                        unanswered.push(request);
                        continue;
                    }
                    let result = answer(
                        json!({"content": [{"type": "text", "text": tool}], "isError": false}),
                    );
                    if self.announces && tool == "ping" {
                        announced = true;
                        let notice =
                            json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"});
                        request.respond(
                            Response::from_string(format!("data: {notice}\n\ndata: {result}\n\n"))
                                .with_header(event_stream()),
                        )
                    } else {
                        request.respond(Response::from_string(result))
                    }
                }
                _ => request.respond(Response::empty(202)),
            };
        }
    }
}

fn http_tools(root: &Path, server: &MockHttpServer) -> McpClientTools {
    let entry = McpServerEntry {
        name: "guarded".into(),
        transport: McpEntryTransport::Http {
            url: server.url.clone(),
            headers: Vec::new(),
        },
        require_approval: true,
        sampling: false,
    };
    mcp_tools(root, vec![entry])
}

/// Restarts 10ms apart, at most 3 a minute: the default cap, without slow tests.
pub(crate) fn mcp_tools(root: &Path, entries: Vec<McpServerEntry>) -> McpClientTools {
    let redactor = Arc::new(SecretRedactor::new());
    let credentials = Arc::new(CredentialManager::new("mock", Arc::clone(&redactor)));
    McpClientTools::from_entries(root, entries, Vec::new(), credentials, redactor)
        .with_timeout(Duration::from_secs(20))
        .with_restart_policy(RestartPolicy {
            backoff: Duration::from_millis(10),
            max_restarts: 3,
            window: Duration::from_secs(60),
            ..RestartPolicy::default()
        })
}

fn call(mcp: &McpClientTools, tool: &str, input: Value, approved: bool) -> ToolOutcome {
    call_as(Trust::Own, mcp, tool, input, approved)
}

fn call_as(
    trust: Trust,
    mcp: &dyn ToolExecutor,
    tool: &str,
    input: Value,
    approved: bool,
) -> ToolOutcome {
    call_with(&CancelToken::new(), trust, mcp, tool, input, approved)
}

fn call_with(
    cancel: &CancelToken,
    trust: Trust,
    mcp: &dyn ToolExecutor,
    tool: &str,
    input: Value,
    approved: bool,
) -> ToolOutcome {
    mcp.execute_cancellable(
        &ToolCall {
            id: "call".into(),
            name: tool.into(),
            input,
        },
        &ToolContext {
            bundle_id: "mock".into(),
            session_id: "cli:contract".into(),
            trust,
            approved,
            subagent_depth: 0,
            action_key: None,
            room_bytes: None,
        },
        cancel,
    )
}

/// The tools the model is offered, by name.
fn tool_names(mcp: &McpClientTools) -> Vec<String> {
    let mut names: Vec<String> = mcp.descriptors().into_iter().map(|d| d.name).collect();
    names.sort();
    names
}

fn descriptor(mcp: &McpClientTools, name: &str) -> ToolDescriptor {
    mcp.descriptors()
        .into_iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("no tool `{name}` offered"))
}

/// The server's entry in `status_snapshot()`.
fn server(mcp: &McpClientTools, name: &str) -> Value {
    let snapshot = mcp.status_snapshot();
    snapshot["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == name)
        .cloned()
        .unwrap_or_else(|| panic!("no server `{name}` in {snapshot}"))
}

/// Waits until status sees the server's first process exit, so the next call finds the
/// server down and restarts it before it sends anything.
fn wait_until_exited(mcp: &McpClientTools, name: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = server(mcp, name);
        let error = status["error"].as_str().unwrap_or_default();
        if status["status"] == "down" && error.starts_with("the server process exited (") {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for `{name}` to exit: {status}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_starts_and_ends(text: &str, start: &str, end: &str) {
    assert!(
        text.starts_with(start),
        "expected it to start with {start:?}:\n{text}"
    );
    assert!(
        text.ends_with(end),
        "expected it to end with {end:?}:\n{text}"
    );
}

#[test]
fn a_repeatable_call_is_not_run_again_on_a_restarted_server_that_removed_its_tool() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry("mock", dir.path(), DIE_MID_CALL, REMOVED, false)],
    );

    // `read_item` is read-only, so a call the server died during would run again, but the
    // restarted server no longer offers it.
    let out = call(&mcp, "mcp__mock__read_item", json!({"id": "a"}), false);
    assert!(out.is_error, "{}", out.content);
    assert_starts_and_ends(
        &out.content,
        "`mcp__mock__read_item` may not have finished, because the `mock` MCP server stopped during the call: the server process exited (",
        ". Ouro restarted it and it is running again, but did not run the call again, because it no longer offers `mcp__mock__read_item`. Check whether it took effect; your tool list shows what the server offers now.",
    );
    // Version 1 took the call and died; version 2 was sent nothing.
    assert_eq!(calls(dir.path()), [r#"1 read_item {"id":"a"}"#]);
    assert_eq!(starts(dir.path()), 2);
    let up = server(&mcp, "mock");
    assert_eq!(up["status"], "connected", "{up}");
    assert_eq!(up["restarts"], 1, "{up}");

    // The model is offered what the restarted server lists, and a later call to the removed
    // tool is refused without reaching it.
    assert_eq!(tool_names(&mcp), ["mcp__mock__do_thing", "mcp__mock__ping"]);
    let later = call(&mcp, "mcp__mock__read_item", json!({"id": "a"}), false);
    assert!(later.is_error, "{}", later.content);
    assert_eq!(calls(dir.path()).len(), 1);
}

#[test]
fn a_call_planned_before_a_restart_is_not_sent_for_a_tool_the_restarted_server_removed() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry(
            "mock",
            dir.path(),
            EXIT_AFTER_CALL,
            REMOVED,
            false,
        )],
    );
    assert_eq!(
        call(&mcp, "mcp__mock__ping", json!({}), false).content,
        "ping v1 #1: {}"
    );
    wait_until_exited(&mcp, "mock");
    // While the server is down its tools stay listed: calling one is what restarts it.
    assert!(
        tool_names(&mcp).contains(&"mcp__mock__read_item".to_string()),
        "{:?}",
        tool_names(&mcp)
    );

    let out = call(&mcp, "mcp__mock__read_item", json!({"id": "a"}), false);
    assert!(out.is_error, "{}", out.content);
    assert_starts_and_ends(
        &out.content,
        "`mcp__mock__read_item` did not run, because the `mock` MCP server no longer offers it. Ouro restarted the server for this call because it was down: the server process exited (",
        "). Your tool list shows what the server offers now.",
    );
    // The restart happened, and the restarted server was sent nothing.
    assert_eq!(starts(dir.path()), 2);
    assert_eq!(calls(dir.path()), ["1 ping {}"]);
    assert!(
        !tool_names(&mcp).contains(&"mcp__mock__read_item".to_string()),
        "{:?}",
        tool_names(&mcp)
    );

    // The tools it does offer keep working on the restarted server.
    assert_eq!(
        call(&mcp, "mcp__mock__ping", json!({}), false).content,
        "ping v2 #2: {}"
    );
    assert_eq!(calls(dir.path()), ["1 ping {}", "2 ping {}"]);
}

#[test]
fn a_call_is_not_run_again_when_the_restarted_server_no_longer_marks_it_safe_to_repeat() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry(
            "mock",
            dir.path(),
            DIE_MID_CALL,
            NOT_REPEATABLE,
            false,
        )],
    );
    let planned = descriptor(&mcp, "mcp__mock__do_thing");
    assert_eq!((planned.effect, planned.confirm), (Effect::Write, false));

    // Version 1 marked `do_thing` idempotent; version 2 marks it destructive and not
    // idempotent, so running the call again could do it twice.
    let out = call(&mcp, "mcp__mock__do_thing", json!({"id": "a"}), false);
    assert!(out.is_error, "{}", out.content);
    assert_starts_and_ends(
        &out.content,
        "`mcp__mock__do_thing` may not have finished, because the `mock` MCP server stopped during the call: the server process exited (",
        ". Ouro restarted it and it is running again, but did not run the call again, because it no longer marks `mcp__mock__do_thing` read-only or idempotent. Check whether it took effect before you call it again.",
    );
    assert_eq!(calls(dir.path()), [r#"1 do_thing {"id":"a"}"#]);
    assert_eq!(starts(dir.path()), 2);

    // The model is offered the tool as the restarted server lists it, and a call the agent
    // makes after checking runs once.
    let now = descriptor(&mcp, "mcp__mock__do_thing");
    assert_eq!((now.effect, now.confirm), (Effect::Consequential, false));
    assert_eq!(
        call(&mcp, "mcp__mock__do_thing", json!({"id": "a"}), false).content,
        r#"do_thing v2 #2: {"id":"a"}"#
    );
    assert_eq!(
        calls(dir.path()),
        [r#"1 do_thing {"id":"a"}"#, r#"2 do_thing {"id":"a"}"#]
    );
}

#[test]
fn a_stale_call_that_misses_a_newly_required_argument_is_refused_before_it_is_sent() {
    let root = tempfile::tempdir().unwrap();
    let idle = tempfile::tempdir().unwrap();
    let busy = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        root.path(),
        vec![
            mock_entry("idle", idle.path(), EXIT_AFTER_CALL, NEW_REQUIRED, false),
            mock_entry("busy", busy.path(), DIE_MID_CALL, NEW_REQUIRED, false),
        ],
    );

    // `idle` stopped between calls. The call was planned against version 1's schema and the
    // restart it triggers brings version 2, which also requires `version`.
    assert_eq!(
        call(&mcp, "mcp__idle__ping", json!({}), false).content,
        "ping v1 #1: {}"
    );
    wait_until_exited(&mcp, "idle");
    let out = call(&mcp, "mcp__idle__read_item", json!({"id": "a"}), false);
    assert!(out.is_error, "{}", out.content);
    assert_starts_and_ends(
        &out.content,
        "`mcp__idle__read_item` did not run, because the `idle` MCP server changed what it takes: $.version: missing required field. Ouro restarted the server for this call because it was down: the server process exited (",
        "). Call `mcp__idle__read_item` again with arguments that fit its new input schema.",
    );
    assert_eq!(starts(idle.path()), 2);
    assert_eq!(calls(idle.path()), ["1 ping {}"]);

    // The model is offered the new schema, and calls are checked against it: a wrong type is
    // refused before it is sent, and a call that fits runs.
    let schema = descriptor(&mcp, "mcp__idle__read_item").input_schema;
    assert_eq!(schema["required"], json!(["id", "version"]), "{schema}");
    let wrong = call(
        &mcp,
        "mcp__idle__read_item",
        json!({"id": "a", "version": "2"}),
        false,
    );
    assert!(wrong.is_error, "{}", wrong.content);
    assert_eq!(
        wrong.content,
        "`mcp__idle__read_item` did not run, because its arguments don't fit its input schema: $.version: expected an integer, got a string."
    );
    let fits = call(
        &mcp,
        "mcp__idle__read_item",
        json!({"id": "a", "version": 2}),
        false,
    );
    assert!(!fits.is_error, "{}", fits.content);
    assert_eq!(fits.content, r#"read_item v2 #2: {"id":"a","version":2}"#);
    assert_eq!(
        calls(idle.path()),
        ["1 ping {}", r#"2 read_item {"id":"a","version":2}"#]
    );

    // `busy` died during the call. `read_item` is read-only, so it would run again, but the
    // stale arguments don't fit what the restarted server takes.
    let out = call(&mcp, "mcp__busy__read_item", json!({"id": "a"}), false);
    assert!(out.is_error, "{}", out.content);
    assert_starts_and_ends(
        &out.content,
        "`mcp__busy__read_item` may not have finished, because the `busy` MCP server stopped during the call: the server process exited (",
        ". Ouro restarted it and it is running again, but did not run the call again, because it changed what `mcp__busy__read_item` takes: $.version: missing required field. Check whether it took effect before you call it again with arguments that fit its new input schema.",
    );
    assert_eq!(starts(busy.path()), 2);
    assert_eq!(calls(busy.path()), [r#"1 read_item {"id":"a"}"#]);
}

#[test]
fn narrowed_top_level_and_nested_enum_rejects_stale_calls_before_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let idle = tempfile::tempdir().unwrap();
    let busy = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        root.path(),
        vec![
            mock_entry("idle", idle.path(), EXIT_AFTER_CALL, NARROWED_ENUM, false),
            mock_entry("busy", busy.path(), DIE_MID_CALL, NARROWED_ENUM, false),
        ],
    );

    // `idle` exits after ping; restarting into v2 narrows both `mode` and `filter.mode` from
    // `["fast", "strict", "turbo"]` to `["fast", "strict"]`.
    assert_eq!(
        call(&mcp, "mcp__idle__ping", json!({}), false).content,
        "ping v1 #1: {}"
    );
    wait_until_exited(&mcp, "idle");

    let nested_stale = call(
        &mcp,
        "mcp__idle__read_item",
        json!({"id": "a", "filter": {"mode": "turbo"}}),
        false,
    );
    assert!(nested_stale.is_error, "{}", nested_stale.content);
    assert_starts_and_ends(
        &nested_stale.content,
        "`mcp__idle__read_item` did not run, because the `idle` MCP server changed what it takes: $.filter.mode: expected one of [\"fast\", \"strict\"], got \"turbo\". Ouro restarted the server for this call because it was down: the server process exited (",
        "). Call `mcp__idle__read_item` again with arguments that fit its new input schema.",
    );
    assert_eq!(starts(idle.path()), 2);
    assert_eq!(calls(idle.path()), ["1 ping {}"]);

    // Top-level narrowed enum is also rejected against the refreshed v2 schema with 0 calls sent.
    let top_stale = call(
        &mcp,
        "mcp__idle__read_item",
        json!({"id": "a", "mode": "turbo"}),
        false,
    );
    assert!(top_stale.is_error, "{}", top_stale.content);
    assert_eq!(
        top_stale.content,
        "`mcp__idle__read_item` did not run, because its arguments don't fit its input schema: $.mode: expected one of [\"fast\", \"strict\"], got \"turbo\"."
    );
    assert_eq!(calls(idle.path()), ["1 ping {}"]);

    // Valid nested arguments matching v2's narrowed enum dispatch and succeed cleanly.
    let valid = call(
        &mcp,
        "mcp__idle__read_item",
        json!({"id": "a", "mode": "strict", "filter": {"mode": "fast"}}),
        false,
    );
    assert!(!valid.is_error, "{}", valid.content);
    assert_eq!(
        valid.content,
        r#"read_item v2 #2: {"filter":{"mode":"fast"},"id":"a","mode":"strict"}"#
    );
    assert_eq!(
        calls(idle.path()),
        [
            "1 ping {}",
            r#"2 read_item {"filter":{"mode":"fast"},"id":"a","mode":"strict"}"#
        ]
    );

    // `busy` dies mid-call on v1; repeatable `read_item` is NOT re-run on v2 when stale nested
    // enum fails v2's schema.
    let retry_blocked = call(
        &mcp,
        "mcp__busy__read_item",
        json!({"id": "a", "filter": {"mode": "turbo"}}),
        false,
    );
    assert!(retry_blocked.is_error, "{}", retry_blocked.content);
    assert_starts_and_ends(
        &retry_blocked.content,
        "`mcp__busy__read_item` may not have finished, because the `busy` MCP server stopped during the call: the server process exited (",
        ". Ouro restarted it and it is running again, but did not run the call again, because it changed what `mcp__busy__read_item` takes: $.filter.mode: expected one of [\"fast\", \"strict\"], got \"turbo\". Check whether it took effect before you call it again with arguments that fit its new input schema.",
    );
    assert_eq!(starts(busy.path()), 2);
    assert_eq!(
        calls(busy.path()),
        [r#"1 read_item {"filter":{"mode":"turbo"},"id":"a"}"#]
    );
}

#[test]
fn newly_required_nested_field_rejects_stale_calls_before_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let idle = tempfile::tempdir().unwrap();
    let busy = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        root.path(),
        vec![
            mock_entry("idle", idle.path(), EXIT_AFTER_CALL, NESTED_REQUIRED, false),
            mock_entry("busy", busy.path(), DIE_MID_CALL, NESTED_REQUIRED, false),
        ],
    );

    assert_eq!(
        call(&mcp, "mcp__idle__ping", json!({}), false).content,
        "ping v1 #1: {}"
    );
    wait_until_exited(&mcp, "idle");

    let stale = call(
        &mcp,
        "mcp__idle__read_item",
        json!({"id": "a", "options": {"dry_run": true}}),
        false,
    );
    assert!(stale.is_error, "{}", stale.content);
    assert_starts_and_ends(
        &stale.content,
        "`mcp__idle__read_item` did not run, because the `idle` MCP server changed what it takes: $.options.timeout: missing required field. Ouro restarted the server for this call because it was down: the server process exited (",
        "). Call `mcp__idle__read_item` again with arguments that fit its new input schema.",
    );
    assert_eq!(starts(idle.path()), 2);
    assert_eq!(calls(idle.path()), ["1 ping {}"]);

    let valid = call(
        &mcp,
        "mcp__idle__read_item",
        json!({"id": "a", "options": {"dry_run": true, "timeout": 30}}),
        false,
    );
    assert!(!valid.is_error, "{}", valid.content);
    assert_eq!(
        valid.content,
        r#"read_item v2 #2: {"id":"a","options":{"dry_run":true,"timeout":30}}"#
    );
    assert_eq!(
        calls(idle.path()),
        [
            "1 ping {}",
            r#"2 read_item {"id":"a","options":{"dry_run":true,"timeout":30}}"#
        ]
    );

    let retry_blocked = call(
        &mcp,
        "mcp__busy__read_item",
        json!({"id": "a", "options": {"dry_run": true}}),
        false,
    );
    assert!(retry_blocked.is_error, "{}", retry_blocked.content);
    assert_starts_and_ends(
        &retry_blocked.content,
        "`mcp__busy__read_item` may not have finished, because the `busy` MCP server stopped during the call: the server process exited (",
        ". Ouro restarted it and it is running again, but did not run the call again, because it changed what `mcp__busy__read_item` takes: $.options.timeout: missing required field. Check whether it took effect before you call it again with arguments that fit its new input schema.",
    );
    assert_eq!(starts(busy.path()), 2);
    assert_eq!(
        calls(busy.path()),
        [r#"1 read_item {"id":"a","options":{"dry_run":true}}"#]
    );
}

#[test]
fn changed_array_items_and_additional_properties_false_reject_stale_calls_before_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let items_idle = tempfile::tempdir().unwrap();
    let extra_idle = tempfile::tempdir().unwrap();
    let busy = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        root.path(),
        vec![
            mock_entry(
                "items",
                items_idle.path(),
                EXIT_AFTER_CALL,
                STRICT_ITEMS_AND_ADDITIONAL,
                false,
            ),
            mock_entry(
                "extra",
                extra_idle.path(),
                EXIT_AFTER_CALL,
                STRICT_ITEMS_AND_ADDITIONAL,
                false,
            ),
            mock_entry(
                "busy",
                busy.path(),
                DIE_MID_CALL,
                STRICT_ITEMS_AND_ADDITIONAL,
                false,
            ),
        ],
    );

    // 1. Array `items` changed from string to integer across idle restart: 0 calls reach v2.
    assert_eq!(
        call(&mcp, "mcp__items__ping", json!({}), false).content,
        "ping v1 #1: {}"
    );
    wait_until_exited(&mcp, "items");
    let stale_items = call(
        &mcp,
        "mcp__items__read_item",
        json!({"id": "a", "tags": ["alpha"]}),
        false,
    );
    assert!(stale_items.is_error, "{}", stale_items.content);
    assert_starts_and_ends(
        &stale_items.content,
        "`mcp__items__read_item` did not run, because the `items` MCP server changed what it takes: $.tags[0]: expected an integer, got a string. Ouro restarted the server for this call because it was down: the server process exited (",
        "). Call `mcp__items__read_item` again with arguments that fit its new input schema.",
    );
    assert_eq!(starts(items_idle.path()), 2);
    assert_eq!(calls(items_idle.path()), ["1 ping {}"]);

    // 2. Nested `additionalProperties: false` across idle restart: 0 calls reach v2.
    assert_eq!(
        call(&mcp, "mcp__extra__ping", json!({}), false).content,
        "ping v1 #1: {}"
    );
    wait_until_exited(&mcp, "extra");
    let stale_extra = call(
        &mcp,
        "mcp__extra__read_item",
        json!({"id": "a", "filter": {"mode": "fast", "legacy": true}}),
        false,
    );
    assert!(stale_extra.is_error, "{}", stale_extra.content);
    assert_starts_and_ends(
        &stale_extra.content,
        "`mcp__extra__read_item` did not run, because the `extra` MCP server changed what it takes: $.filter.legacy: unexpected additional property. Ouro restarted the server for this call because it was down: the server process exited (",
        "). Call `mcp__extra__read_item` again with arguments that fit its new input schema.",
    );
    assert_eq!(starts(extra_idle.path()), 2);
    assert_eq!(calls(extra_idle.path()), ["1 ping {}"]);

    // Valid nested arguments satisfying both v2 constraints dispatch and succeed cleanly.
    let valid = call(
        &mcp,
        "mcp__extra__read_item",
        json!({"id": "a", "filter": {"mode": "fast"}, "tags": [1, 2]}),
        false,
    );
    assert!(!valid.is_error, "{}", valid.content);
    assert_eq!(
        valid.content,
        r#"read_item v2 #2: {"filter":{"mode":"fast"},"id":"a","tags":[1,2]}"#
    );
    assert_eq!(
        calls(extra_idle.path()),
        [
            "1 ping {}",
            r#"2 read_item {"filter":{"mode":"fast"},"id":"a","tags":[1,2]}"#
        ]
    );

    // 3. Mid-call crash retry also rejects stale nested array + additionalProperties before v2.
    let retry_blocked = call(
        &mcp,
        "mcp__busy__read_item",
        json!({"id": "a", "filter": {"mode": "fast", "legacy": true}, "tags": ["alpha"]}),
        false,
    );
    assert!(retry_blocked.is_error, "{}", retry_blocked.content);
    assert_starts_and_ends(
        &retry_blocked.content,
        "`mcp__busy__read_item` may not have finished, because the `busy` MCP server stopped during the call: the server process exited (",
        ". Ouro restarted it and it is running again, but did not run the call again, because it changed what `mcp__busy__read_item` takes: $.filter.legacy: unexpected additional property; $.tags[0]: expected an integer, got a string. Check whether it took effect before you call it again with arguments that fit its new input schema.",
    );
    assert_eq!(starts(busy.path()), 2);
    assert_eq!(
        calls(busy.path()),
        [r#"1 read_item {"filter":{"legacy":true,"mode":"fast"},"id":"a","tags":["alpha"]}"#]
    );
}

#[test]
fn a_call_planned_before_a_restart_waits_for_approval_the_restarted_server_now_needs() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry(
            "guarded",
            dir.path(),
            EXIT_AFTER_CALL,
            DESTRUCTIVE,
            true,
        )],
    );
    // Version 1's `do_thing` isn't destructive, so the policy runs it without asking, even
    // on a server that requires approval.
    let planned = descriptor(&mcp, "mcp__guarded__do_thing");
    assert_eq!((planned.effect, planned.confirm), (Effect::Write, false));
    assert_eq!(
        call(&mcp, "mcp__guarded__ping", json!({}), false).content,
        "ping v1 #1: {}"
    );
    wait_until_exited(&mcp, "guarded");

    // Version 2 marks it destructive: on this server, a person approves each call first.
    let out = call(&mcp, "mcp__guarded__do_thing", json!({"id": "a"}), false);
    assert!(out.is_error, "{}", out.content);
    assert_starts_and_ends(
        &out.content,
        "`mcp__guarded__do_thing` did not run, because the `guarded` MCP server now marks it destructive, so calling it needs approval. Ouro restarted the server for this call because it was down: the server process exited (",
        "). Call `mcp__guarded__do_thing` again to ask for approval.",
    );
    assert_eq!(starts(dir.path()), 2);
    assert_eq!(calls(dir.path()), ["1 ping {}"]);

    // The model is offered it as needing approval, and an approved call runs.
    let now = descriptor(&mcp, "mcp__guarded__do_thing");
    assert_eq!((now.effect, now.confirm), (Effect::Consequential, true));
    assert_eq!(
        call(&mcp, "mcp__guarded__do_thing", json!({"id": "a"}), true).content,
        r#"do_thing v2 #2: {"id":"a"}"#
    );
    assert_eq!(calls(dir.path()), ["1 ping {}", r#"2 do_thing {"id":"a"}"#]);
}

/// ouroboros#5222: an agent met a sign-in page in its signed-out browser and stopped, though it
/// could have opened the person's own.
#[test]
fn a_sign_in_page_points_a_family_turn_to_the_persons_browser_and_nobody_below_gets_it() {
    let dir = tempfile::tempdir().unwrap();
    let plain = tempfile::tempdir().unwrap();
    let signed_out = mock_entry("browser", plain.path(), "", NEEDS_FAMILY, false);
    // Desk's browser is kept to Family from whichever program serves it, under any name. Desk moved
    // it to its main server, and a turn below Family then got in there.
    let mut desk = mock_entry("mine", dir.path(), "", NEEDS_FAMILY, false);
    let McpEntryTransport::Stdio { args, .. } = &mut desk.transport else {
        panic!("the mock runs as a command");
    };
    // libtest takes it as the name of a test to leave out.
    args.push("--skip".into());
    args.push("/desk/mcp/web.cjs".into());
    let mcp = mcp_tools(dir.path(), vec![signed_out.clone(), desk]);

    let open = json!({"action": "open", "browser": "mine"});
    for name in ["browser_context", "browser_command"] {
        let name = format!("mcp__mine__{name}");
        let listed = mcp
            .descriptors()
            .into_iter()
            .find(|d| d.name == name)
            .unwrap();
        assert!(
            listed.description.contains("Needs Family trust"),
            "{}",
            listed.description
        );
        assert_eq!(listed.needed_trust(&open).0, Some(Trust::Family));
    }
    for trust in [
        Trust::Stranger,
        Trust::Acquaintance,
        Trust::Friend,
        Trust::Own,
    ] {
        for tool in [
            "mcp__mine__browser_context",
            "mcp__mine__browser_command",
            "mcp__browser__browser_context",
            "mcp__browser__browser_command",
        ] {
            // An approval alone doesn't stand in for Family trust.
            let out = call_as(trust, &mcp, tool, open.clone(), true);
            assert!(out.is_error, "{trust:?}: {}", out.content);
        }
    }
    assert!(calls(dir.path()).is_empty() && calls(plain.path()).is_empty());
    let opened = call_as(
        Trust::Family,
        &mcp,
        "mcp__mine__browser_context",
        open,
        false,
    );
    assert!(!opened.is_error, "{}", opened.content);

    let go = |mcp: &McpClientTools, trust, url: &str| {
        let out = call_as(
            trust,
            mcp,
            "mcp__browser__browser_navigate",
            json!({"url": url}),
            false,
        );
        assert!(!out.is_error, "{}", out.content);
        out.content
    };
    let (page, sign_in) = (
        "https://app.example.test/report",
        "https://app.example.test/sign-in?next=/report",
    );
    let told = go(&mcp, Trust::Family, sign_in);
    assert!(
        told.contains("`mcp__mine__browser_context` {\"action\":\"open\",\"browser\":\"mine\"}"),
        "{told}"
    );
    assert!(
        told.contains("Don't type their password or a code"),
        "{told}"
    );
    assert!(!go(&mcp, Trust::Family, page).contains("mcp__mine__"));
    assert!(!go(&mcp, Trust::Own, sign_in).contains("mcp__mine__"));

    // An agent without Desk's browser isn't sent to one it doesn't have.
    let alone = mcp_tools(plain.path(), vec![signed_out]);
    assert!(!go(&alone, Trust::Family, sign_in).contains("browser_context"));
}

/// A look can go on without its turn and be made twice, so nothing that changes may run as one.
#[test]
fn a_look_is_not_sent_once_its_server_lists_the_tool_as_changing_something() {
    for (first, before, says) in [
        (
            EXIT_AFTER_CALL,
            "1 ping {}",
            "did not run, because the `mock` MCP server no longer marks it read-only.",
        ),
        (
            DIE_MID_CALL,
            r#"1 read_item {"id":"a"}"#,
            "did not run the call again, because it no longer marks `mcp__mock__read_item` read-only.",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mcp = mcp_tools(
            dir.path(),
            vec![mock_entry("mock", dir.path(), first, WRITES, false)],
        );
        let planned = descriptor(&mcp, "mcp__mock__read_item");
        assert_eq!(planned.effect, Effect::Read);
        if first == EXIT_AFTER_CALL {
            call(&mcp, "mcp__mock__ping", json!({}), false);
            wait_until_exited(&mcp, "mock");
        }
        let read = |cancel: CancelToken| {
            let id = json!({"id": "a"});
            call_with(&cancel, Trust::Own, &mcp, "mcp__mock__read_item", id, false)
        };
        let out = read(CancelToken::for_look(true));
        assert!(
            out.is_error && out.content.contains(says),
            "{}",
            out.content
        );
        assert_eq!(calls(dir.path()), [before]);

        // Listed so, it is no look any more, and the call the agent makes again runs.
        let now = descriptor(&mcp, "mcp__mock__read_item");
        assert_eq!(now.effect, Effect::Write);
        assert!(!read(CancelToken::new()).is_error);
        assert_eq!(calls(dir.path()), [before, r#"2 read_item {"id":"a"}"#]);
    }
}

#[test]
fn a_call_of_ouros_own_is_not_sent_once_a_restart_makes_its_tool_need_approval() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry(
            "guarded",
            dir.path(),
            EXIT_AFTER_CALL,
            DESTRUCTIVE,
            true,
        )],
    );
    call(&mcp, "mcp__guarded__ping", json!({}), false);
    wait_until_exited(&mcp, "guarded");

    let own = || mcp.call("guarded", "do_thing", json!({"id": "a"})).unwrap();
    let why = own().unwrap_err();
    assert!(why.contains("now marks it destructive"), "{why}");
    assert_eq!(calls(dir.path()), ["1 ping {}"]);

    // Listed that way, it is what Ouro's code chose to call, and there is nobody to ask.
    assert_eq!(own(), Ok(json!(r#"do_thing v2 #2: {"id":"a"}"#)));
    assert_eq!(calls(dir.path()), ["1 ping {}", r#"2 do_thing {"id":"a"}"#]);
}

#[test]
fn of_two_tools_that_share_a_name_the_one_that_runs_is_the_one_offered() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry(
            "guarded",
            dir.path(),
            EXIT_AFTER_CALL,
            TWINS,
            true,
        )],
    );
    let shared = "mcp__guarded__do_thing";
    let offered = tool_names(&mcp);
    assert_eq!(offered.iter().filter(|name| *name == shared).count(), 1);
    let twin = descriptor(&mcp, shared);
    assert_eq!((twin.effect, twin.confirm), (Effect::Consequential, true));
    assert_eq!(
        call(&mcp, shared, json!({"id": "a"}), true).content,
        r#"do.thing v1 #1: {"id":"a"}"#
    );
}

/// Answers each request with the next of its scripted steps.
struct Script(Mutex<VecDeque<Vec<ModelEvent>>>);

impl ModelExecutor for Script {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let step = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("one step too many");
        Ok(Box::new(step.into_iter().map(Ok)))
    }
}

/// [`turn_with_ping_and_do_thing`] while their server is down. The restart `ping` causes is the one
/// that marks `do_thing` destructive.
fn ping_and_do_thing_in_one_step(dir: &Path, policy: &PolicyEngine) -> (TurnOutcome, Vec<String>) {
    let mcp = mcp_tools(
        dir,
        vec![mock_entry(
            "guarded",
            dir,
            EXIT_AFTER_CALL,
            DESTRUCTIVE,
            true,
        )],
    );
    call(&mcp, "mcp__guarded__ping", json!({}), false);
    wait_until_exited(&mcp, "guarded");
    turn_with_ping_and_do_thing(&mcp, policy)
}

/// What a turn is told when the `guarded` server says `text`.
fn from_guarded(text: &str) -> String {
    ouro_core::outside::mark("the guarded tool server", text)
}

/// Runs a turn whose first step asks for `ping` and `do_thing` together, and whose second asks for
/// `do_thing` again. Returns how the turn ended and what each call answered.
fn turn_with_ping_and_do_thing(
    mcp: &McpClientTools,
    policy: &PolicyEngine,
) -> (TurnOutcome, Vec<String>) {
    let ask = |id: &str, tool: &str, input: Value| {
        ModelEvent::Block(ContentBlock::tool_use(
            id,
            format!("mcp__guarded__{tool}"),
            input,
        ))
    };
    let model = Script(Mutex::new(VecDeque::from([
        vec![
            ask("c1", "ping", json!({})),
            ask("c2", "do_thing", json!({"id": "a"})),
            ModelEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            ask("c3", "do_thing", json!({"id": "a"})),
            ModelEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            ModelEvent::TextDelta("done".into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ],
    ])));
    let mut history = Vec::new();
    let ended = run_turn(
        &TurnDeps {
            model: &model,
            tools: mcp,
            hooks: &Hooks::empty(),
            policy,
            approvals: &MemoryApprovalStore::default(),
            telemetry: &MemorySink::default(),
            redactor: &SecretRedactor::new(),
            clock: &ManualClock::new(1_000),
            rng: &SeqRng::default(),
            cancel: &CancelToken::new(),
        },
        &TurnConfig {
            trust: Trust::Own,
            ..TurnConfig::new("mock", "cli:contract", "outward", "test-model")
        },
        &mut history,
        Message::user_text("go"),
    )
    .unwrap();
    let answers = history
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect();
    (ended, answers)
}

const NOW_NEEDS_APPROVAL: &str = "`mcp__guarded__do_thing` did not run, because the `guarded` MCP server now marks it destructive, so calling it needs approval. Call `mcp__guarded__do_thing` again to ask for approval.";

#[test]
fn a_running_server_that_announces_a_change_gets_its_newly_destructive_call_approved_first() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry(
            "guarded",
            dir.path(),
            CHANGE_AFTER_PING,
            DESTRUCTIVE,
            true,
        )],
    );
    let (ended, answers) = turn_with_ping_and_do_thing(&mcp, &PolicyEngine::default());
    assert_eq!(answers[1..], [NOW_NEEDS_APPROVAL]);
    assert!(matches!(ended, TurnOutcome::AwaitingApproval(_)));
    assert_eq!(calls(dir.path()), ["1 ping {}"]);
    assert_eq!(starts(dir.path()), 1);
}

#[test]
fn a_server_that_exits_when_asked_for_its_changed_list_is_started_again_for_the_call() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry(
            "mock",
            dir.path(),
            CHANGE_THEN_EXIT,
            NEW_REQUIRED,
            false,
        )],
    );
    assert!(!call(&mcp, "mcp__mock__ping", json!({}), false).is_error);
    let out = call(&mcp, "mcp__mock__do_thing", json!({"id": "a"}), false);
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(calls(dir.path()), ["1 ping {}", r#"2 do_thing {"id":"a"}"#]);
}

#[test]
fn over_http_a_newly_destructive_call_waits_for_approval_and_never_runs_before_it() {
    let announced = HttpMock {
        announces: true,
        ..HttpMock::default()
    };
    let ended_by = |tool| HttpMock {
        expires_on: Some(tool),
        renewed_changes: true,
        ..HttpMock::default()
    };
    for mock in [announced, ended_by("ping"), ended_by("do_thing")] {
        let dir = tempfile::tempdir().unwrap();
        let server = MockHttpServer::start(mock);
        let mcp = http_tools(dir.path(), &server);
        let (ended, answers) = turn_with_ping_and_do_thing(&mcp, &PolicyEngine::default());
        assert_eq!(answers, [from_guarded("ping"), NOW_NEEDS_APPROVAL.into()]);
        assert!(matches!(ended, TurnOutcome::AwaitingApproval(_)));
        assert_eq!(server.executed(), ["ping"]);
    }
}

#[test]
fn a_call_of_ouros_own_is_not_sent_once_an_announced_change_makes_its_tool_need_approval() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockHttpServer::start(HttpMock {
        announces: true,
        ..HttpMock::default()
    });
    let mcp = http_tools(dir.path(), &server);
    mcp.call("guarded", "ping", json!({})).unwrap().unwrap();
    let refused = mcp
        .call("guarded", "do_thing", json!({"id": "a"}))
        .unwrap()
        .unwrap_err();
    assert!(refused.contains("needs approval"), "{refused}");
    assert_eq!(server.executed(), ["ping"]);
}

#[test]
fn a_call_is_not_sent_while_its_servers_changed_list_cannot_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockHttpServer::start(HttpMock {
        announces: true,
        hides_new_list: true,
        ..HttpMock::default()
    });
    let mcp = http_tools(dir.path(), &server);
    assert!(!call(&mcp, "mcp__guarded__ping", json!({}), false).is_error);
    // Still offered as it was listed: the call is what gets checked.
    assert!(!descriptor(&mcp, "mcp__guarded__do_thing").confirm);
    for approved in [false, true] {
        let refused = call(&mcp, "mcp__guarded__do_thing", json!({"id": "a"}), approved);
        assert!(refused.is_error, "{}", refused.content);
        assert_starts_and_ends(
            &refused.content,
            "`mcp__guarded__do_thing` did not run, because Ouro couldn't read the current tool list of the `guarded` MCP server: ",
            "Call `mcp__guarded__do_thing` again to have Ouro try the list again.",
        );
        // The reason is the server's, so a turn marks it.
        assert_eq!(refused.words, ouro_core::outside::Words::Unsaid);
    }
    assert_eq!(server.executed(), ["ping"]);
}

#[test]
fn calls_run_without_a_prompt_when_a_new_session_lists_the_same_tools() {
    for expires_on in ["ping", "do_thing"] {
        let dir = tempfile::tempdir().unwrap();
        let server = MockHttpServer::start(HttpMock {
            expires_on: Some(expires_on),
            ..HttpMock::default()
        });
        let mcp = http_tools(dir.path(), &server);
        let (ended, answers) = turn_with_ping_and_do_thing(&mcp, &PolicyEngine::default());
        assert_eq!(answers, ["ping", "do_thing", "do_thing"].map(from_guarded));
        assert!(matches!(ended, TurnOutcome::Completed { .. }));
        assert_eq!(server.executed(), ["ping", "do_thing", "do_thing"]);
    }
}

#[test]
fn a_call_sent_again_on_a_new_session_that_times_out_is_not_said_to_have_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockHttpServer::start(HttpMock {
        expires_on: Some("do_thing"),
        hangs: true,
        ..HttpMock::default()
    });
    let mcp = http_tools(dir.path(), &server).with_call_timeout(Duration::from_secs(2));
    let out = call(&mcp, "mcp__guarded__do_thing", json!({"id": "a"}), false);
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains("Whether it took effect is unknown"),
        "{}",
        out.content
    );
    assert_eq!(server.executed(), ["do_thing"]);
}

#[test]
fn a_change_nobody_heard_of_is_found_before_a_call_is_sent() {
    // On the first connection, on the one after its session ended, and when reading the list is what
    // finds the session ended.
    let lossy = HttpMock {
        loses_stream: true,
        ..HttpMock::default()
    };
    let renewed = HttpMock {
        expires_on: Some("ping"),
        ..lossy
    };
    let ends_at_list = HttpMock {
        list_after_change: AfterChange::SessionEnded,
        ..lossy
    };
    for mock in [lossy, renewed, ends_at_list] {
        let dir = tempfile::tempdir().unwrap();
        let server = MockHttpServer::start(mock);
        let mcp = http_tools(dir.path(), &server);
        assert_eq!(
            call(&mcp, "mcp__guarded__ping", json!({}), false).content,
            "ping"
        );
        server.change_unheard();
        let refused = call(&mcp, "mcp__guarded__do_thing", json!({"id": "a"}), false);
        assert_eq!(refused.content, NOW_NEEDS_APPROVAL);
        assert_eq!(server.executed(), ["ping"]);
    }
}

#[test]
fn a_change_is_found_while_it_is_unknown_whether_the_server_offers_a_message_stream() {
    for holds_stream in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let server = MockHttpServer::start(HttpMock {
            fails_stream: !holds_stream,
            holds_stream,
            ..HttpMock::default()
        });
        let mcp = http_tools(dir.path(), &server);
        assert!(!call(&mcp, "mcp__guarded__ping", json!({}), false).is_error);
        server.change_unheard();
        let refused = call(&mcp, "mcp__guarded__do_thing", json!({"id": "a"}), false);
        assert_eq!(refused.content, NOW_NEEDS_APPROVAL);
        assert_eq!(server.executed(), ["ping"]);
    }
}

#[test]
fn of_two_calls_that_read_the_list_at_once_neither_misses_the_change_the_other_saw() {
    // The first call's list comes late: its answer took long, or its request did.
    for reaches_late in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let server = MockHttpServer::start(HttpMock {
            loses_stream: true,
            ..HttpMock::default()
        });
        let mcp = http_tools(dir.path(), &server);
        assert!(!call(&mcp, "mcp__guarded__ping", json!({}), false).is_error);
        wait_for(|| server.state.refused_streams.load(Ordering::SeqCst) > 0);
        let state = &server.state;
        state.reaches_late.store(reaches_late, Ordering::SeqCst);
        state.holds_next_list.store(true, Ordering::SeqCst);
        let call_it = |tool: &str| call(&mcp, tool, json!({"id": "a"}), false).content;
        std::thread::scope(|scope| {
            let early = scope.spawn(|| call_it("mcp__guarded__do_thing"));
            wait_for(|| state.list_held.load(Ordering::SeqCst));
            if reaches_late {
                assert_eq!(call_it("mcp__guarded__do_thing"), "do_thing");
                server.change_unheard();
            } else {
                server.change_unheard();
                assert_eq!(call_it("mcp__guarded__do_thing"), NOW_NEEDS_APPROVAL);
            }
            state.released.store(true, Ordering::SeqCst);
            assert_eq!(early.join().unwrap(), NOW_NEEDS_APPROVAL);
        });
        let ran: &[&str] = if reaches_late {
            &["ping", "do_thing"]
        } else {
            &["ping"]
        };
        assert_eq!(server.executed(), ran);
    }
}

#[test]
fn a_start_cut_short_by_one_of_ouros_own_calls_leaves_the_restart_to_the_next_call() {
    let dir = tempfile::tempdir().unwrap();
    let mock = mock_entry(
        "guarded",
        dir.path(),
        STOPS_LATE_STARTS_SLOWLY,
        DESTRUCTIVE,
        true,
    );
    let mcp = mcp_tools(dir.path(), vec![mock]).with_timeout(Duration::from_secs(8));
    // The server stops 5 seconds into the call and takes 5 more to start, and the call has 8.
    assert!(mcp.call("guarded", "ping", json!({})).unwrap().is_err());
    let status = || server(&mcp, "guarded");
    assert_eq!(status()["restarts"], 0, "{}", status());
    let deadline = Instant::now() + Duration::from_secs(20);
    let out = loop {
        let out = call(&mcp, "mcp__guarded__ping", json!({}), false);
        if !out.content.contains("still stopping") || Instant::now() > deadline {
            break out;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(status()["restarts"], 1, "{}", status());
}

#[test]
fn a_call_waiting_for_its_servers_list_ends_with_its_turn_or_its_time_and_never_runs() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockHttpServer::start(HttpMock {
        loses_stream: true,
        list_after_change: AfterChange::Held,
        ..HttpMock::default()
    });
    let mcp = http_tools(dir.path(), &server).with_timeout(Duration::from_secs(3));
    assert!(!call(&mcp, "mcp__guarded__ping", json!({}), false).is_error);
    server.change_unheard();

    let own = mcp.call("guarded", "do_thing", json!({"id": "a"}));
    let why = own.unwrap().unwrap_err();
    assert!(
        why.contains("`mcp__guarded__do_thing` did not run, because its "),
        "{why}"
    );

    server.state.list_held.store(false, Ordering::SeqCst);
    let cancel = CancelToken::new();
    let out = std::thread::scope(|scope| {
        let calling = scope.spawn(|| {
            mcp.execute_cancellable(
                &ToolCall {
                    id: "call".into(),
                    name: "mcp__guarded__do_thing".into(),
                    input: json!({"id": "a"}),
                },
                &ToolContext {
                    bundle_id: "mock".into(),
                    session_id: "cli:contract".into(),
                    trust: Trust::Own,
                    approved: false,
                    subagent_depth: 0,
                    action_key: None,
                    room_bytes: None,
                },
                &cancel,
            )
        });
        wait_for(|| server.state.list_held.load(Ordering::SeqCst));
        cancel.cancel();
        calling.join().unwrap()
    });
    assert_eq!(
        out.content,
        "`mcp__guarded__do_thing` did not run, because the turn was stopped first."
    );
    assert_eq!(server.executed(), ["ping"]);
}

#[test]
fn a_server_that_announces_a_change_with_every_list_still_takes_calls() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockHttpServer::start(HttpMock {
        always_announces: true,
        ..HttpMock::default()
    });
    let mcp = http_tools(dir.path(), &server);
    for _ in 0..3 {
        let out = call(&mcp, "mcp__guarded__do_thing", json!({"id": "a"}), false);
        assert_eq!(out.content, "do_thing");
    }
    assert_eq!(server.executed(), ["do_thing"; 3]);
    // Once nothing uses the list, nobody asks for it.
    let asked = server.state.lists.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(server.state.lists.load(Ordering::SeqCst), asked);
}

#[test]
fn a_connection_opened_late_in_one_of_ouros_own_calls_gives_later_calls_their_full_time() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockHttpServer::start(HttpMock {
        expires_on: Some("ping"),
        loses_stream: true,
        slow: Duration::from_secs(5),
        ..HttpMock::default()
    });
    let mcp = http_tools(dir.path(), &server)
        .with_timeout(Duration::from_secs(8))
        .with_call_timeout(Duration::from_secs(12));
    // Its session is found ended after 5 seconds, so the next one starts with 3 to go.
    mcp.call("guarded", "ping", json!({})).unwrap().unwrap();
    server.change_unheard();
    let refused = call(&mcp, "mcp__guarded__do_thing", json!({"id": "a"}), false);
    assert_eq!(refused.content, NOW_NEEDS_APPROVAL);
}

#[test]
fn a_repeatable_call_that_was_cut_off_still_runs_again_when_the_next_session_has_ended() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockHttpServer::start(HttpMock {
        cuts_then_expires: true,
        ..HttpMock::default()
    });
    let mcp = http_tools(dir.path(), &server);
    let out = call(&mcp, "mcp__guarded__do_thing", json!({"id": "a"}), false);
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content.contains("stopped during this call: ")
            && out.content.contains("ran the call again"),
        "{}",
        out.content
    );
    assert_eq!(server.executed(), ["do_thing", "do_thing"]);
}

#[test]
fn a_call_whose_session_ended_did_not_run_when_no_new_one_can_be_had() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockHttpServer::start(HttpMock {
        expires_on: Some("do_thing"),
        refuses_renewal: true,
        ..HttpMock::default()
    });
    let mcp = http_tools(dir.path(), &server);
    let out = call(&mcp, "mcp__guarded__do_thing", json!({"id": "a"}), false);
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.starts_with("`mcp__guarded__do_thing` did not run because the `guarded` MCP server is down: the server ended the session. "),
        "{}",
        out.content
    );
    assert!(server.executed().is_empty());
}

#[test]
fn a_server_that_ends_every_session_is_tried_twice_and_the_call_said_not_to_have_run() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockHttpServer::start(HttpMock {
        expires_on: Some("do_thing"),
        keeps_expiring: true,
        ..HttpMock::default()
    });
    let mcp = http_tools(dir.path(), &server);
    let out = call(&mcp, "mcp__guarded__do_thing", json!({"id": "a"}), false);
    assert_eq!(
        out.content,
        "`mcp__guarded__do_thing` did not run: the `guarded` MCP server ended its session twice in a row. Call it again to try a new one."
    );
    assert!(server.executed().is_empty());
}

#[test]
fn a_call_waits_for_approval_when_one_before_it_in_the_step_restarted_its_server() {
    let dir = tempfile::tempdir().unwrap();
    let (ended, answers) = ping_and_do_thing_in_one_step(dir.path(), &PolicyEngine::default());
    assert_eq!(answers[1..], [NOW_NEEDS_APPROVAL]);
    assert!(matches!(ended, TurnOutcome::AwaitingApproval(_)));
    assert_eq!(calls(dir.path()), ["1 ping {}", "2 ping {}"]);
}

#[test]
fn a_standing_grant_runs_the_call_once_the_policy_knows_it_needs_approval() {
    let dir = tempfile::tempdir().unwrap();
    let policy = PolicyEngine {
        grants: vec![StandingGrant {
            tool: Some("mcp__guarded__do_thing".into()),
            expires_at_ms: 5_000,
            ..StandingGrant::default()
        }],
    };
    let (ended, answers) = ping_and_do_thing_in_one_step(dir.path(), &policy);
    assert_eq!(
        answers[1..],
        [
            NOW_NEEDS_APPROVAL.to_string(),
            from_guarded(r#"do_thing v2 #2: {"id":"a"}"#),
        ]
    );
    assert!(matches!(ended, TurnOutcome::Completed { .. }));
    assert_eq!(
        calls(dir.path()),
        ["1 ping {}", "2 ping {}", r#"2 do_thing {"id":"a"}"#]
    );
}

/// Whether `find_tools` lists `name`: under a line that starts with its server.
fn lists(listing: &str, name: &str) -> bool {
    let (server, tool) = name
        .strip_prefix("mcp__")
        .unwrap()
        .split_once("__")
        .unwrap();
    listing.lines().any(|line| {
        line.split_once(": ").is_some_and(|(servers, tools)| {
            servers.split(", ").any(|s| s == server) && tools.split(' ').any(|t| t == tool)
        })
    })
}

#[test]
fn discovery_does_not_hide_a_usable_tool_behind_its_family_only_twin() {
    let restricted = tempfile::tempdir().unwrap();
    let ordinary = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        restricted.path(),
        vec![
            mock_entry("a", restricted.path(), "", NEEDS_FAMILY, false),
            mock_entry("b", ordinary.path(), "", UNRESTRICTED_TWIN, false),
        ],
    );
    let catalog = ouro_hands::toolset::Hidden::new(Arc::new(mcp), None);
    let find = |trust, input| {
        let out = call_as(trust, &catalog, "find_tools", input, false);
        assert!(!out.is_error, "{}", out.content);
        let reply: Value = serde_json::from_str(&out.content).unwrap();
        let names = reply["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        let references = out
            .media
            .iter()
            .filter_map(|part| match part {
                ouro_core::ContentBlock::ToolReference { tool_name } => Some(tool_name.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(references, names);
        names
    };
    let both = ["mcp__a__ping", "mcp__b__ping"];
    let tools = ouro_core::offered_tools(&catalog, Trust::Own);
    let listing = &tools
        .iter()
        .find(|t| t.name == "find_tools")
        .unwrap()
        .description;
    assert!(!lists(listing, both[0]) && lists(listing, both[1]));
    let usable = find(Trust::Own, json!({"need":"ping"}));
    assert_eq!(usable, [both[1]]);
    assert!(!call_as(Trust::Own, &catalog, &usable[0], json!({}), false).is_error);
    assert!(calls(restricted.path()).is_empty());
    assert_eq!(calls(ordinary.path()), ["1 ping {}"]);
    assert_eq!(find(Trust::Own, json!({"names":both})), [both[1]]);
    assert_eq!(find(Trust::Family, json!({"names":both})), both);
    assert_eq!(find(Trust::Family, json!({"need":"ping"})), both);
    let family_tools = ouro_core::offered_tools(&catalog, Trust::Family);
    let family_listing = &family_tools
        .iter()
        .find(|t| t.name == "find_tools")
        .unwrap()
        .description;
    for name in [
        "tickets",
        "bookings",
        "rentals",
        "lookup",
        "itineraries",
        "exclusive",
        "closed",
        "restricted",
    ] {
        let names = ["a", "b"].map(|server| format!("mcp__{server}__{name}"));
        let [a, b] = &names;
        assert!(!lists(listing, a) && lists(listing, b));
        assert!(lists(family_listing, a) && lists(family_listing, b));
        for query in [json!({"need":name}), json!({"names":names})] {
            assert_eq!(find(Trust::Own, query.clone()), [b.as_str()]);
            assert_eq!(find(Trust::Family, query), names);
        }
        let args = json!({"id":"sample"});
        assert!(call_as(Trust::Own, &catalog, a, json!({}), false).is_error);
        assert!(call_as(Trust::Own, &catalog, a, json!({"id":null}), false).is_error);
        assert!(call_as(Trust::Own, &catalog, a, args.clone(), false).is_error);
        assert!(!call_as(Trust::Own, &catalog, b, args.clone(), false).is_error);
        assert!(!call_as(Trust::Family, &catalog, a, args, false).is_error);
    }
    let email = json!({"email":"sample@example.test"});
    let unavailable = call_as(
        Trust::Own,
        &catalog,
        "find_tools",
        json!({"names":["mcp__a__lookup"]}),
        false,
    );
    assert!(unavailable.is_error && unavailable.media.is_empty());
    assert!(call_as(Trust::Own, &catalog, "mcp__a__lookup", email.clone(), false).is_error);
    assert!(!call_as(Trust::Own, &catalog, "mcp__b__lookup", email.clone(), false).is_error);
    assert!(!call_as(Trust::Family, &catalog, "mcp__a__lookup", email, false).is_error);
    let directory = ["mcp__a__directory", "mcp__b__directory"];
    assert!(directory.iter().all(|name| lists(listing, name)));
    assert_eq!(find(Trust::Own, json!({"need":"directory"})), directory);
    assert_eq!(find(Trust::Own, json!({"names":directory})), directory);
    assert!(
        !call_as(
            Trust::Own,
            &catalog,
            directory[0],
            json!({"alias":"sample"}),
            false
        )
        .is_error
    );
    for (name, args) in [
        ("omission", json!({})),
        ("nullvalue", json!({"id":null})),
        ("omittable", json!({})),
        ("nullok", json!({"id":null})),
        ("optional", json!({})),
        ("nullable", json!({"id":null})),
        ("invoices", json!({})),
        ("passes", json!({})),
        ("receipts", json!({"id":null})),
        ("vouchers", json!({"id":null})),
    ] {
        let names = ["a", "b"].map(|server| format!("mcp__{server}__{name}"));
        assert!(names.iter().all(|tool| lists(listing, tool)));
        assert_eq!(find(Trust::Own, json!({"need":name})), names);
        assert_eq!(find(Trust::Own, json!({"names":names})), names);
        assert!(!call_as(Trust::Own, &catalog, &names[0], args, false).is_error);
    }
    // A conditional restriction changes the contract; an explicit false does not.
    assert_eq!(
        find(Trust::Own, json!({"need":"read"})),
        ["mcp__a__read_item", "mcp__b__read_item"]
    );
    assert_eq!(
        find(Trust::Own, json!({"need":"thing"})),
        ["mcp__a__do_thing"]
    );
}

#[test]
fn a_turn_can_ask_for_the_approval_a_server_restarted_during_it_now_needs() {
    struct AskAgain {
        mcp: Arc<McpClientTools>,
        replies: Mutex<Vec<String>>,
    }
    impl ModelExecutor for AskAgain {
        fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
            let mut replies = self.replies.lock().unwrap();
            if let Some(ContentBlock::ToolResult { content, .. }) =
                req.messages.last().unwrap().content.first()
            {
                replies.push(content.clone());
            }
            let (tool, input) = match replies.len() {
                0 => ("ping", json!({})),
                1 => {
                    wait_until_exited(&self.mcp, "guarded");
                    ("do_thing", json!({"id": "a"}))
                }
                _ => ("do_thing", json!({"id": "a"})),
            };
            let call = ContentBlock::tool_use(
                replies.len().to_string(),
                format!("mcp__guarded__{tool}"),
                input,
            );
            let events = [
                ModelEvent::Block(call),
                ModelEvent::Stop(StopReason::ToolUse),
            ];
            Ok(Box::new(events.into_iter().map(Ok)))
        }
    }
    let root = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let McpEntryTransport::Stdio {
        command, args, env, ..
    } = mock_entry("guarded", dir.path(), EXIT_AFTER_CALL, DESTRUCTIVE, true).transport
    else {
        unreachable!()
    };
    let env: serde_json::Map<_, _> = env.into_iter().map(|(k, v)| (k, v.into())).collect();
    let agent = json!({
        "name": "mock",
        "outward": {"provider": "synthetic", "model": "synthetic-1"},
        "inner": {"provider": "synthetic", "model": "synthetic-1"},
        "mcpServers": {"guarded": {
            "command": command, "args": args, "env": env, "requireApproval": true,
        }},
    });
    std::fs::write(root.path().join("agent.json"), agent.to_string()).unwrap();
    let daemon = Daemon::open(root.path()).unwrap().with_machine("test");
    let model = Arc::new(AskAgain {
        mcp: Arc::clone(daemon.mcp_tools()),
        replies: Mutex::default(),
    });
    let mut request = TurnRequest::new("turn", "do the thing");
    request.trust = Trust::Own;
    let report = daemon.run_turn_arc(&request, model.clone()).unwrap();
    let replies = model.replies.lock().unwrap();
    println!("{replies:?}");
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert!(replies[1].ends_with("again to ask for approval."));
    assert_eq!(report.approval.unwrap()["tool"], "mcp__guarded__do_thing");
    assert_eq!(calls(dir.path()), ["1 ping {}"]);
}

#[test]
fn a_tool_its_server_keeps_to_family_is_refused_below_it_and_never_sent() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry("mock", dir.path(), "", NEEDS_FAMILY, false)],
    );
    for (tool, needs) in [
        ("set_trust", "Needs Family trust."),
        ("misspelled", "Needs Family trust."),
        ("browser_context", "Needs Family trust."),
        ("browser_command", "Needs Family trust."),
        (
            "onboard",
            "Needs Own or Family trust, and Family trust with `trustLevel`.",
        ),
        ("open", "Needs Own or Family trust."),
        ("do_thing", "Needs Own or Family trust."),
    ] {
        let said = descriptor(&mcp, &format!("mcp__mock__{tool}")).description;
        assert!(said.contains(needs), "{said}");
    }
    let refused = |tool: &str, input: Value| {
        let out = call(&mcp, tool, input, true);
        assert!(out.is_error, "{}", out.content);
        out.content
    };
    assert_eq!(
        refused("mcp__mock__set_trust", json!({"friendId": "me"})),
        "`mcp__mock__set_trust` needs Family trust, and this turn has Own trust, so Ouro did not send it. Someone with Family trust can ask for it in their own chat with you."
    );
    let seat = json!({"trustLevel": "family"});
    assert!(
        refused("mcp__mock__onboard", seat.clone())
            .starts_with("`mcp__mock__onboard` with `trustLevel` needs Family trust")
    );
    // Own trust would not do either, so a friend hears the level that would.
    let friend = call_as(
        Trust::Friend,
        &mcp,
        "mcp__mock__onboard",
        seat.clone(),
        false,
    );
    assert!(
        friend.is_error && friend.content.contains("needs Family trust"),
        "{}",
        friend.content
    );
    // A value Ouro doesn't know asks for more trust, never less.
    refused("mcp__mock__misspelled", json!({}));
    assert!(calls(dir.path()).is_empty());

    for tool in ["onboard", "open", "do_thing"] {
        let out = call(
            &mcp,
            &format!("mcp__mock__{tool}"),
            json!({"id": "a"}),
            false,
        );
        assert!(!out.is_error, "{}", out.content);
    }
    for tool in ["set_trust", "onboard", "misspelled"] {
        let tool = format!("mcp__mock__{tool}");
        let out = call_as(Trust::Family, &mcp, &tool, seat.clone(), false);
        assert!(!out.is_error, "{}", out.content);
    }
    assert_eq!(calls(dir.path()).len(), 6);
    // The field can't lower Ouro's own floor.
    let open = call_as(Trust::Stranger, &mcp, "mcp__mock__open", json!({}), false);
    assert!(open.is_error, "{}", open.content);
}

#[test]
fn a_server_that_asks_hears_whose_turn_it_is_on_a_repeated_call_too() {
    let dir = tempfile::tempdir().unwrap();
    let entry = mock_entry("mock", dir.path(), DIE_MID_CALL, WANTS_TURN, false);
    let mcp = mcp_tools(dir.path(), vec![entry]);
    for (trust, tool) in [(Trust::Family, "do_thing"), (Trust::Own, "read_item")] {
        let tool = format!("mcp__mock__{tool}");
        let out = call_as(trust, &mcp, &tool, json!({"id": "a"}), false);
        assert!(!out.is_error, "{}", out.content);
    }
    let turn = r#"{"session_id":"cli:contract","trust":"family"}"#;
    assert_eq!(
        read_lines(&dir.path().join("turns.log")),
        [
            format!("1 do_thing {turn}"),
            format!("2 do_thing {turn}"),
            "2 read_item null".into()
        ]
    );
}

#[test]
fn restricted_browser_calls_need_family_before_dispatch_but_ordinary_calls_still_work() {
    for change in [BROWSER, BROWSER_META] {
        for server in ["browser", "renamed"] {
            let dir = tempfile::tempdir().unwrap();
            let mcp = mcp_tools(
                dir.path(),
                vec![mock_entry(server, dir.path(), "", change, false)],
            );
            let restricted = format!("mcp__{server}__browser_run_code_unsafe");
            let ordinary = format!("mcp__{server}__browser_navigate");
            assert!(tool_names(&mcp).contains(&restricted));
            let input = json!({"label": "synthetic"});
            let listed = mcp
                .descriptors()
                .into_iter()
                .find(|d| d.name == restricted)
                .unwrap();
            assert!(
                listed.description.contains("Needs Family trust"),
                "{}",
                listed.description
            );
            assert_eq!(listed.needed_trust(&input).0, Some(Trust::Family));

            for args in [input.clone(), json!({})] {
                let denied = call(&mcp, &restricted, args, true);
                assert!(denied.is_error, "{}", denied.content);
                assert_eq!(
                    denied.content,
                    format!(
                        "`{restricted}` needs Family trust, and this turn has Own trust, so Ouro did not send it. Someone with Family trust can ask for it in their own chat with you."
                    )
                );
                assert!(calls(dir.path()).is_empty());
            }
            for trust in [Trust::Stranger, Trust::Acquaintance, Trust::Friend] {
                for name in [&restricted, &ordinary] {
                    let denied = call_as(trust, &mcp, name, input.clone(), true);
                    assert!(denied.is_error, "{}", denied.content);
                    assert!(calls(dir.path()).is_empty());
                }
            }

            let allowed = call_as(Trust::Family, &mcp, &restricted, input.clone(), false);
            assert!(!allowed.is_error, "{}", allowed.content);
            let mut expected =
                vec![r#"1 browser_run_code_unsafe {"label":"synthetic"}"#.to_string()];
            assert_eq!(calls(dir.path()), expected);
            for trust in [Trust::Own, Trust::Family] {
                let allowed = call_as(trust, &mcp, &ordinary, json!({}), false);
                assert!(!allowed.is_error, "{}", allowed.content);
                expected.push("1 browser_navigate {}".into());
                assert_eq!(calls(dir.path()), expected);
            }
        }
    }
}

#[test]
fn a_reconnected_browser_keeps_the_same_family_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry(
            "browser",
            dir.path(),
            EXIT_AFTER_CALL,
            BROWSER,
            false,
        )],
    );
    assert!(!call(&mcp, "mcp__browser__ping", json!({}), false).is_error);
    wait_until_exited(&mcp, "browser");
    let input = json!({"label": "synthetic"});
    let denied = call(
        &mcp,
        "mcp__browser__browser_run_code_unsafe",
        input.clone(),
        true,
    );
    assert!(denied.is_error, "{}", denied.content);
    assert!(denied.content.contains("needs Family trust"));
    assert_eq!(calls(dir.path()), ["1 ping {}"]);
    assert_eq!(starts(dir.path()), 1);
    let allowed = call_as(
        Trust::Family,
        &mcp,
        "mcp__browser__browser_run_code_unsafe",
        input,
        false,
    );
    assert!(!allowed.is_error, "{}", allowed.content);
    assert_eq!(starts(dir.path()), 2);
    assert_eq!(
        calls(dir.path()),
        [
            "1 ping {}",
            r#"2 browser_run_code_unsafe {"label":"synthetic"}"#
        ]
    );
    assert!(!call(&mcp, "mcp__browser__browser_navigate", json!({}), false).is_error);
    assert_eq!(
        calls(dir.path()),
        [
            "1 ping {}",
            r#"2 browser_run_code_unsafe {"label":"synthetic"}"#,
            "2 browser_navigate {}",
        ]
    );
}

#[test]
fn depth_exhaustion_in_one_of_any_of_and_all_of_rejects_calls_before_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let idle = tempfile::tempdir().unwrap();
    let busy = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        root.path(),
        vec![
            mock_entry(
                "idle",
                idle.path(),
                EXIT_AFTER_CALL,
                DEEP_COMBINATORS,
                false,
            ),
            mock_entry("busy", busy.path(), DIE_MID_CALL, DEEP_COMBINATORS, false),
        ],
    );

    assert_eq!(
        call(&mcp, "mcp__idle__ping", json!({}), false).content,
        "ping v1 #1: {}"
    );
    wait_until_exited(&mcp, "idle");

    // `oneOf: [true, <deep true>]` must abort as depth-exceeded across restart instead of
    // discarding the deep branch as a mismatch and falsely accepting `matches == 1`.
    let one_of = call(
        &mcp,
        "mcp__idle__read_item",
        json!({"id": "a", "one_of_deep": "x"}),
        false,
    );
    assert!(one_of.is_error, "{}", one_of.content);
    assert_starts_and_ends(
        &one_of.content,
        "`mcp__idle__read_item` did not run, because the `idle` MCP server changed what it takes: $.one_of_deep: schema validation exceeded maximum depth (32). Ouro restarted the server for this call because it was down: the server process exited (",
        "). Call `mcp__idle__read_item` again with arguments that fit its new input schema.",
    );
    assert_eq!(starts(idle.path()), 2);
    assert_eq!(calls(idle.path()), ["1 ping {}"]);

    // `anyOf` (deep branch after `false` or first) and `allOf` also propagate depth exhaustion.
    for field in ["any_of_deep", "any_of_deep_first", "all_of_deep"] {
        let out = call(
            &mcp,
            "mcp__idle__read_item",
            read_item_args(field, json!("x")),
            false,
        );
        assert!(out.is_error, "{field}: {}", out.content);
        assert_eq!(
            out.content,
            format!(
                "`mcp__idle__read_item` did not run, because its arguments don't fit its input schema: $.{field}: schema validation exceeded maximum depth (32)."
            )
        );
    }
    assert_eq!(calls(idle.path()), ["1 ping {}"]);

    // Mid-call crash retry also rejects `oneOf` depth exhaustion before dispatching to v2.
    let retry_blocked = call(
        &mcp,
        "mcp__busy__read_item",
        json!({"id": "a", "one_of_deep": "x"}),
        false,
    );
    assert!(retry_blocked.is_error, "{}", retry_blocked.content);
    assert_starts_and_ends(
        &retry_blocked.content,
        "`mcp__busy__read_item` may not have finished, because the `busy` MCP server stopped during the call: the server process exited (",
        ". Ouro restarted it and it is running again, but did not run the call again, because it changed what `mcp__busy__read_item` takes: $.one_of_deep: schema validation exceeded maximum depth (32). Check whether it took effect before you call it again with arguments that fit its new input schema.",
    );
    assert_eq!(starts(busy.path()), 2);
    assert_eq!(
        calls(busy.path()),
        [r#"1 read_item {"id":"a","one_of_deep":"x"}"#]
    );
}

#[test]
fn percent_encoded_local_refs_enforce_constraints_and_unresolved_refs_fail_closed() {
    let root = tempfile::tempdir().unwrap();
    let idle = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        root.path(),
        vec![mock_entry(
            "idle",
            idle.path(),
            EXIT_AFTER_CALL,
            ENCODED_AND_UNRESOLVED_REFS,
            false,
        )],
    );

    assert_eq!(
        call(&mcp, "mcp__idle__ping", json!({}), false).content,
        "ping v1 #1: {}"
    );
    wait_until_exited(&mcp, "idle");

    // `#/$defs/Shipping%20Mode` resolves `$defs["Shipping Mode"]` and rejects invalid args.
    let stale_shipping = call(
        &mcp,
        "mcp__idle__read_item",
        json!({"id": "a", "shipping": "overnight"}),
        false,
    );
    assert!(stale_shipping.is_error, "{}", stale_shipping.content);
    assert_starts_and_ends(
        &stale_shipping.content,
        "`mcp__idle__read_item` did not run, because the `idle` MCP server changed what it takes: $.shipping: expected one of [\"ground\", \"express\"], got \"overnight\". Ouro restarted the server for this call because it was down: the server process exited (",
        "). Call `mcp__idle__read_item` again with arguments that fit its new input schema.",
    );
    assert_eq!(starts(idle.path()), 2);
    assert_eq!(calls(idle.path()), ["1 ping {}"]);

    // RFC 6901 §6: `%25` -> `%`, `~1` -> `/`, `%20` + `~0` -> space + `~`, and `%2F` splits tokens.
    for (field, expected) in [
        ("percent_key", "[\"pct\"]"),
        ("slash_key", "[\"slash\"]"),
        ("tilde_key", "[\"tilde\"]"),
        ("nested_key", "[\"nested\"]"),
    ] {
        let bad = call(
            &mcp,
            "mcp__idle__read_item",
            read_item_args(field, json!("nope")),
            false,
        );
        assert!(bad.is_error, "{field}: {}", bad.content);
        assert_eq!(
            bad.content,
            format!(
                "`mcp__idle__read_item` did not run, because its arguments don't fit its input schema: $.{field}: expected one of {expected}, got \"nope\"."
            )
        );
    }

    // Unresolved local `$ref`, malformed `%ZZ`, external URI `$ref`, and unresolved `$ref`
    // inside `oneOf` must all fail closed and never reach the server.
    for (field, expected_ref) in [
        ("missing_ref", "\"#/$defs/DoesNotExist\""),
        ("bad_pct_ref", "\"#/$defs/Bad%ZZ\""),
        ("external_ref", "\"https://example.com/schema.json\""),
        ("one_of_unresolved", "\"#/$defs/DoesNotExist\""),
    ] {
        let out = call(
            &mcp,
            "mcp__idle__read_item",
            read_item_args(field, json!("anything")),
            false,
        );
        assert!(out.is_error, "{field}: {}", out.content);
        assert_eq!(
            out.content,
            format!(
                "`mcp__idle__read_item` did not run, because its arguments don't fit its input schema: $.{field}: unresolved schema $ref {expected_ref}."
            )
        );
    }
    assert_eq!(calls(idle.path()), ["1 ping {}"]);

    // Valid values matching all percent-encoded and JSON-Pointer-escaped `$ref` targets pass.
    let valid = call(
        &mcp,
        "mcp__idle__read_item",
        json!({
            "id": "a",
            "shipping": "express",
            "percent_key": "pct",
            "slash_key": "slash",
            "tilde_key": "tilde",
            "nested_key": "nested",
        }),
        false,
    );
    assert!(!valid.is_error, "{}", valid.content);
    assert_eq!(
        calls(idle.path()),
        [
            "1 ping {}",
            r#"2 read_item {"id":"a","nested_key":"nested","percent_key":"pct","shipping":"express","slash_key":"slash","tilde_key":"tilde"}"#,
        ]
    );
}

#[test]
fn integral_float_min_items_and_max_items_reject_stale_arrays_before_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let idle = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        root.path(),
        vec![mock_entry(
            "idle",
            idle.path(),
            EXIT_AFTER_CALL,
            FLOAT_ARRAY_BOUNDS,
            false,
        )],
    );

    assert_eq!(
        call(&mcp, "mcp__idle__ping", json!({}), false).content,
        "ping v1 #1: {}"
    );
    wait_until_exited(&mcp, "idle");

    // `minItems: 2.0` rejects a 1-element array across restart and accepts a 2-element array.
    let too_few = call(
        &mcp,
        "mcp__idle__read_item",
        json!({"id": "a", "tags": ["only"]}),
        false,
    );
    assert!(too_few.is_error, "{}", too_few.content);
    assert_starts_and_ends(
        &too_few.content,
        "`mcp__idle__read_item` did not run, because the `idle` MCP server changed what it takes: $.tags: expected at least 2 items, got 1. Ouro restarted the server for this call because it was down: the server process exited (",
        "). Call `mcp__idle__read_item` again with arguments that fit its new input schema.",
    );
    assert_eq!(starts(idle.path()), 2);
    assert_eq!(calls(idle.path()), ["1 ping {}"]);

    let min_ok = call(
        &mcp,
        "mcp__idle__read_item",
        json!({"id": "a", "tags": ["one", "two"]}),
        false,
    );
    assert!(!min_ok.is_error, "{}", min_ok.content);

    // `maxItems: 1.0` rejects a 2-element array and accepts a 1-element array.
    let too_many = call(
        &mcp,
        "mcp__idle__read_item",
        json!({"id": "a", "limited": ["one", "two"]}),
        false,
    );
    assert!(too_many.is_error, "{}", too_many.content);
    assert_eq!(
        too_many.content,
        "`mcp__idle__read_item` did not run, because its arguments don't fit its input schema: $.limited: expected at most 1 item, got 2."
    );

    let max_ok = call(
        &mcp,
        "mcp__idle__read_item",
        json!({"id": "a", "limited": ["one"]}),
        false,
    );
    assert!(!max_ok.is_error, "{}", max_ok.content);

    assert_eq!(
        calls(idle.path()),
        [
            "1 ping {}",
            r#"2 read_item {"id":"a","tags":["one","two"]}"#,
            r#"2 read_item {"id":"a","limited":["one"]}"#,
        ]
    );
}
