#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{TestBackend, server};
use ouro_mcp::{
    Client, ClientOptions, DefaultHandler, McpServerConfig, NoSecrets, RestartBudget,
    StdioTransport, connect_with_restarts, serve_stdio,
};
use serde_json::json;
use std::sync::Arc;

/// Re-entered by the tests below: the test executable acts as a stdio MCP server.
#[test]
#[ignore = "child-process helper; run by the stdio tests"]
fn serve_child() {
    println!();
    let srv = server(TestBackend::new());
    serve_stdio(&srv, std::io::stdin(), std::io::stdout()).unwrap();
}

fn child_args() -> Vec<String> {
    [
        "--ignored",
        "--exact",
        "serve_child",
        "--nocapture",
        "--test-threads=1",
    ]
    .map(String::from)
    .to_vec()
}

fn exe() -> String {
    std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

#[test]
fn client_drives_a_real_child_process_over_stdio() {
    let transport = StdioTransport::spawn(&exe(), &child_args(), &[], None).unwrap();
    let client = Client::connect(
        Box::new(transport),
        Arc::new(DefaultHandler),
        ClientOptions::default(),
    )
    .unwrap();
    assert_eq!(client.server_info()["name"], "test-server");
    assert_eq!(
        client
            .call_tool("echo", json!({"text": "piped"}))
            .unwrap()
            .text(),
        "piped"
    );
    client.close();
}

#[test]
fn restart_budget_bounds_reconnect_attempts() {
    let args: Vec<&str> = vec![];
    let config = McpServerConfig::stdio("gone", "ouro-mcp-definitely-not-a-binary", &args);
    let handler: Arc<dyn ouro_mcp::ClientHandler> = Arc::new(DefaultHandler);
    let mut budget = RestartBudget::new(2);
    let err = connect_with_restarts(
        &config,
        &NoSecrets,
        &handler,
        &ClientOptions::default(),
        None,
        &mut budget,
    )
    .err()
    .unwrap();
    assert!(err.to_string().contains("cannot start"));
    assert_eq!(budget.used(), 2);
}

#[test]
fn restart_succeeds_through_config_connect() {
    let args = child_args();
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let config = McpServerConfig::stdio("child", &exe(), &refs);
    let handler: Arc<dyn ouro_mcp::ClientHandler> = Arc::new(DefaultHandler);
    let mut budget = RestartBudget::new(1);
    let client = connect_with_restarts(
        &config,
        &NoSecrets,
        &handler,
        &ClientOptions::default(),
        None,
        &mut budget,
    )
    .unwrap();
    assert_eq!(budget.used(), 0);
    client.ping().unwrap();
}
