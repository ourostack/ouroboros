//! A made-up shop takes Frank's order and drops the connection before it answers. The next try
//! first shows the order that is already there, and every try carries the same number.
//!
//! The shop is this test binary, re-entered as `mock_shop`. It writes each order it takes to its
//! `SHOP_DIR`, once for each number it is given, and stops as its `SHOP_MODE` says.

use ouro_core::redact::SecretRedactor;
use ouro_core::{CancelToken, ToolCall, ToolContext, ToolExecutor, ToolOutcome, Trust};
use ouro_daemon::credentials::CredentialManager;
use ouro_daemon::hands::mcp_client::{
    McpClientTools, McpEntryTransport, McpServerEntry, RestartPolicy,
};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Takes its first order and exits before answering.
const DROPS: &str = "drops";
/// Exits on its first order without taking it.
const LOSES: &str = "loses";
/// Takes its first order and never answers it.
const HANGS: &str = "hangs";
/// Takes its first order, then says it lost touch with the till.
const LOST_TOUCH: &str = "lost_touch";
/// Turns every order down.
const DECLINES: &str = "declines";

const KEY: &str = "bot.ouroboros/idempotency-key";

#[test]
#[ignore = "child-process helper; run by the tests here"]
fn mock_shop() {
    println!();
    let dir = PathBuf::from(std::env::var("SHOP_DIR").unwrap());
    let mode = std::env::var("SHOP_MODE").unwrap();
    let mut out = std::io::stdout();
    for line in std::io::stdin().lock().lines() {
        let Ok(message) = serde_json::from_str::<Value>(&line.unwrap()) else {
            continue;
        };
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let args = &message["params"]["arguments"];
        let text = |t: String, bad: bool| json!({"content": [{"type": "text", "text": t}], "isError": bad});
        let result = match message["method"].as_str().unwrap() {
            "initialize" => json!({
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "shop", "version": "1.0.0"},
            }),
            "tools/list" => json!({"tools": shop_tools(&std::env::var("SHOP_TOOLS").unwrap())}),
            "tools/call" => match message["params"]["name"].as_str().unwrap() {
                "find_order" => {
                    let number = &args["idempotency_key"];
                    let orders = orders(&dir);
                    match orders.iter().position(|o| o["idempotency_key"] == *number) {
                        Some(at) => text(format!("order #{}: {}", at + 1, orders[at]), false),
                        None => text("no order with that number".into(), false),
                    }
                }
                "list_orders" => text(format!("{} orders", orders(&dir).len()), false),
                _ => {
                    let first = !dir.join("asked").exists();
                    writeln!(open_to_add(&dir.join("asked")), "{}", message["params"]).unwrap();
                    if first && mode == LOSES {
                        std::process::exit(1);
                    }
                    let known = args["idempotency_key"].as_str().and_then(|number| {
                        let orders = orders(&dir);
                        orders.iter().position(|o| o["idempotency_key"] == number)
                    });
                    if mode != DECLINES && known.is_none() {
                        writeln!(open_to_add(&dir.join("orders")), "{args}").unwrap();
                    }
                    match mode.as_str() {
                        DROPS if first => std::process::exit(1),
                        HANGS if first => {
                            std::thread::sleep(Duration::from_secs(60));
                            return;
                        }
                        LOST_TOUCH if first => text("till: connection reset by peer".into(), true),
                        DECLINES => text("card declined".into(), true),
                        _ => {
                            let nth = known.map_or(orders(&dir).len(), |at| at + 1);
                            text(format!("ordered #{nth}"), false)
                        }
                    }
                }
            },
            _ => json!({}),
        };
        let answer = json!({"jsonrpc": "2.0", "id": id, "result": result});
        writeln!(out, "{answer}").unwrap();
        out.flush().unwrap();
    }
}

fn shop_tools(which: &str) -> Value {
    let read = json!({"readOnlyHint": true});
    let order = json!({
        "type": "object",
        "properties": {"item": {"type": "string"}, "idempotency_key": {"type": "string"}},
        "required": ["item", "idempotency_key"],
    });
    let plain = json!({"type": "object", "properties": {"item": {"type": "string"}}});
    match which {
        // The shop takes a number and says which tool finds an order by it.
        "looks" => json!([
            {"name": "place_order", "description": "Order from the shop", "inputSchema": order,
             "_meta": {"ouro.bot/look-up": "find_order"}},
            {"name": "find_order", "annotations": read, "inputSchema": {
                "type": "object",
                "properties": {"idempotency_key": {"type": "string"}, "item": {"type": "string"}},
                "required": ["idempotency_key"]}},
        ]),
        // It names a tool Ouro can't fill in by itself.
        "asks_more" => json!([
            {"name": "place_order", "inputSchema": plain, "_meta": {"ouro.bot/look-up": "find"}},
            {"name": "find", "annotations": read, "inputSchema": {
                "type": "object", "properties": {"day": {"type": "string"}}, "required": ["day"]}},
        ]),
        "lists" => json!([
            {"name": "place_order", "inputSchema": plain},
            {"name": "list_orders", "annotations": read, "inputSchema": {"type": "object"}},
        ]),
        _ => json!([
            {"name": "place_order", "inputSchema": plain},
            {"name": "note", "inputSchema": plain},
        ]),
    }
}

fn open_to_add(path: &Path) -> std::fs::File {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true).open(path).unwrap()
}

fn lines(path: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn orders(dir: &Path) -> Vec<Value> {
    lines(&dir.join("orders"))
}

/// What the shop was asked for, whether it took it or not.
fn asked(dir: &Path) -> Vec<Value> {
    lines(&dir.join("asked"))
}

fn numbers(dir: &Path) -> Vec<String> {
    let number = |a: &Value| a["arguments"]["idempotency_key"].as_str().unwrap().into();
    asked(dir).iter().map(number).collect()
}

/// An agent whose bundle and shop are both in `dir`. Another one is the daemon after a restart.
fn agent(dir: &Path, mode: &str, tools: &str) -> McpClientTools {
    let exe = std::env::current_exe().unwrap();
    let args = [
        "--ignored",
        "--exact",
        "mcp_pays_once::mock_shop",
        "--nocapture",
    ];
    let env = [
        ("SHOP_DIR", dir.to_str().unwrap()),
        ("SHOP_MODE", mode),
        ("SHOP_TOOLS", tools),
    ];
    let shop = McpServerEntry {
        name: "shop".into(),
        transport: McpEntryTransport::Stdio {
            command: exe.to_string_lossy().into_owned(),
            args: args.map(String::from).to_vec(),
            env: env.map(|(k, v)| (k.into(), v.into())).to_vec(),
            cwd: None,
        },
        require_approval: false,
        sampling: false,
    };
    let redactor = Arc::new(SecretRedactor::new());
    let credentials = Arc::new(CredentialManager::new("mock", Arc::clone(&redactor)));
    McpClientTools::from_entries(dir, vec![shop], Vec::new(), credentials, redactor)
        .with_timeout(Duration::from_secs(20))
        .with_restart_policy(RestartPolicy {
            backoff: Duration::from_millis(1),
            ..RestartPolicy::default()
        })
}

/// Makes a call under `key`, which another turn's call never has.
fn call(mcp: &McpClientTools, key: &str, tool: &str, input: Value) -> ToolOutcome {
    call_until(mcp, key, tool, input, &CancelToken::new())
}

fn call_until(
    mcp: &McpClientTools,
    key: &str,
    tool: &str,
    input: Value,
    stop: &CancelToken,
) -> ToolOutcome {
    let call = ToolCall {
        id: "call".into(),
        name: format!("mcp__shop__{tool}"),
        input,
    };
    let ctx = ToolContext {
        bundle_id: "mock".into(),
        session_id: "cli:shop".into(),
        trust: Trust::Own,
        approved: false,
        subagent_depth: 0,
        action_key: (!key.is_empty()).then(|| key.into()),
    };
    mcp.execute_cancellable(&call, &ctx, stop)
}

fn order(mcp: &McpClientTools, key: &str, item: &str) -> ToolOutcome {
    call(mcp, key, "place_order", json!({"item": item}))
}

#[track_caller]
fn says(out: &ToolOutcome, is_error: bool, words: &[&str]) {
    assert_eq!(out.is_error, is_error, "{}", out.content);
    for words in words {
        let said = &out.content;
        assert!(said.contains(words), "no {words:?} in: {said}");
    }
}

#[test]
fn an_unknown_payment_is_looked_up_before_it_is_tried_again() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = agent(dir.path(), DROPS, "looks");
    let cut_off = order(&mcp, "m1-1", "lamp");
    let finds = "`mcp__shop__find_order` finds it";
    says(&cut_off, true, &["may not have finished", finds]);
    let shown = order(&mcp, "m2-1", "lamp");
    says(&shown, true, &["was not sent yet", "it answered: order #1"]);
    assert_eq!(asked(dir.path()).len(), 1);

    // It is shown once: then the agent chooses, and the shop knows the number.
    let again = order(&mcp, "m2-2", "lamp");
    says(&again, false, &["ordered #1", "may be that first one"]);
    assert_eq!(orders(dir.path()).len(), 1);
    // Answered, so the next one is a new order.
    assert_eq!(order(&mcp, "m3-1", "lamp").content, "ordered #2");
}

#[test]
fn an_order_the_shop_never_took_is_shown_as_not_there() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = agent(dir.path(), LOSES, "looks");
    order(&mcp, "m1-1", "lamp");
    let shown = order(&mcp, "m1-2", "lamp");
    says(&shown, true, &["it answered: no order with that number"]);
    says(&order(&mcp, "m1-3", "lamp"), false, &["ordered #1"]);
    assert_eq!(orders(dir.path()).len(), 1);
}

#[test]
fn every_try_carries_the_same_number() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = agent(dir.path(), LOSES, "looks");
    for key in ["m1-1", "m2-1", "m3-1"] {
        order(&mcp, key, "lamp");
    }
    let tries = numbers(dir.path());
    assert_eq!(tries.len(), 2);
    assert_eq!(tries[0], tries[1]);
    for sent in asked(dir.path()) {
        assert_eq!(sent["_meta"][KEY], "m1-1");
    }

    // The same order again, and one from a call nothing with a key caused, are orders of their own.
    order(&mcp, "m4-1", "lamp");
    order(&mcp, "", "lamp");
    let mut all = numbers(dir.path());
    all.dedup();
    assert_eq!(all.len(), 3);
}

#[test]
fn a_number_the_agent_gives_is_kept_and_another_one_is_another_order() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = agent(dir.path(), DROPS, "looks");
    let order = |key, number| {
        let input = json!({"item": "lamp", "idempotency_key": number});
        call(&mcp, key, "place_order", input)
    };
    order("m1-1", "frank-1");
    says(&order("m1-2", "frank-2"), true, &["order #1", "`frank-1`"]);
    says(&order("m1-3", "frank-2"), false, &["ordered #2"]);
    assert_eq!(numbers(dir.path()), ["frank-1", "frank-2"]);
}

#[test]
fn a_service_with_no_way_to_look_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = agent(dir.path(), DROPS, "blind");
    let none = "There is no way to look from here";
    says(&order(&mcp, "m1-1", "lamp"), true, &[none]);
    let shown = order(&mcp, "m1-2", "lamp");
    let twice = "could be done twice";
    says(&shown, true, &["was not sent yet", none, twice]);
    assert_eq!(orders(dir.path()).len(), 1);
    // The agent chose.
    says(&order(&mcp, "m1-3", "lamp"), false, &["ordered #2"]);
}

#[test]
fn a_service_ouro_cannot_ask_by_itself_has_its_own_tools_named() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = agent(dir.path(), DROPS, "lists");
    let named = "read-only tools shows it: `mcp__shop__list_orders`";
    says(&order(&mcp, "m1-1", "lamp"), true, &[named]);
    says(&order(&mcp, "m1-2", "lamp"), true, &[named]);

    let dir = tempfile::tempdir().unwrap();
    let mcp = agent(dir.path(), DROPS, "asks_more");
    order(&mcp, "m1-1", "lamp");
    let shown = order(&mcp, "m1-2", "lamp");
    says(&shown, true, &["couldn't ask `mcp__shop__find` by itself"]);
}

#[test]
fn an_order_in_other_words_is_shown_the_one_that_never_answered() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = agent(dir.path(), DROPS, "looks");
    order(&mcp, "m1-1", "lamp");
    let shown = order(&mcp, "m2-1", "a lamp");
    let other = "Another call, {\"item\":\"lamp\"}";
    says(&shown, true, &[other, "order #1", "goes out as a new one"]);
    says(&order(&mcp, "m2-2", "a lamp"), false, &["ordered #2"]);
}

#[test]
fn a_shop_that_lost_touch_or_never_answers_is_unanswered_too() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = agent(dir.path(), LOST_TOUCH, "looks");
    let lost = order(&mcp, "m1-1", "lamp");
    let unknown = "Whether it took effect is unknown";
    says(&lost, true, &["connection reset", unknown]);
    let shown = order(&mcp, "m1-2", "lamp");
    says(&shown, true, &["was not sent yet", "order #1"]);

    let dir = tempfile::tempdir().unwrap();
    let mcp = agent(dir.path(), HANGS, "blind").with_call_timeout(Duration::from_secs(1));
    let silent = order(&mcp, "m1-1", "lamp");
    says(&silent, true, &["showed no progress", "no way to look"]);
    // A turn that was stopped sends nothing more, and the next one is still shown the order.
    let stop = CancelToken::new();
    stop.cancel();
    let stopped = call_until(&mcp, "m1-2", "place_order", json!({"item": "lamp"}), &stop);
    says(&stopped, true, &["was not sent: this turn was stopped"]);
    says(&order(&mcp, "m2-1", "lamp"), true, &["was not sent yet"]);
    assert_eq!(orders(dir.path()).len(), 1);
}

#[test]
fn a_call_that_was_answered_or_does_no_harm_twice_is_not_held_back() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = agent(dir.path(), DECLINES, "looks");
    for key in ["m1-1", "m1-2"] {
        assert_eq!(order(&mcp, key, "lamp").content, "card declined");
    }
    let tries = numbers(dir.path());
    assert_ne!(tries[0], tries[1]);

    let dir = tempfile::tempdir().unwrap();
    let mcp = agent(dir.path(), DROPS, "blind");
    let note = |key| call(&mcp, key, "note", json!({"item": "lamp"}));
    says(&note("m1-1"), true, &["Check whether it took effect"]);
    says(&note("m1-2"), false, &["ordered #2"]);
}

/// Places an order and waits for its answer, until it is killed.
#[test]
#[ignore = "child-process helper; run by the test below"]
fn an_agent_that_is_killed() {
    let dir = PathBuf::from(std::env::var("AGENT_DIR").unwrap());
    order(&agent(&dir, HANGS, "looks"), "m1-1", "lamp");
}

#[test]
fn an_order_cut_off_by_a_restart_is_looked_up_too() {
    let dir = tempfile::tempdir().unwrap();
    let mut before = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "mcp_pays_once::an_agent_that_is_killed",
        ])
        .env("AGENT_DIR", dir.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while orders(dir.path()).is_empty() {
        assert!(Instant::now() < deadline, "the shop never got the order");
        std::thread::sleep(Duration::from_millis(20));
    }
    before.kill().unwrap();
    before.wait().unwrap();

    let after = agent(dir.path(), HANGS, "looks");
    let shown = order(&after, "m2-1", "lamp");
    says(&shown, true, &["was not sent yet", "it answered: order #1"]);
    says(&order(&after, "m2-2", "lamp"), false, &["ordered #1"]);
    assert_eq!(orders(dir.path()).len(), 1);
}

#[test]
fn a_tool_that_buys_says_to_show_the_order_first() {
    let dir = tempfile::tempdir().unwrap();
    let tools = agent(dir.path(), DROPS, "looks").descriptors();
    let about = |name: &str| tools.iter().find(|t| t.name.ends_with(name)).unwrap();
    let order = about("place_order");
    let first = "Before you call it, show the person whose money it is the real order";
    assert!(order.description.contains(first), "{}", order.description);
    assert!(order.description.contains("Leave `idempotency_key` out"));
    assert_eq!(order.input_schema["required"], json!(["item"]));
    assert!(!about("find_order").description.contains(first));
}
