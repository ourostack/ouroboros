use ouro_core::policy::{ApprovalAnswer, PolicyDecision, PolicyEngine};
use ouro_core::redact::SecretRedactor;
use ouro_core::{Effect, ManualClock, ToolCall, ToolContext, ToolExecutor, Trust};
use ouro_daemon::credentials::{CredentialManager, MemoryVaultBackend, VaultSecretBackend};
use ouro_daemon::hands::mcp_client::{
    McpClientTools, McpEntryTransport, McpServerEntry, classify_tool_effect,
};
use ouro_daemon::{Daemon, DaemonTools, ENGINE_VERSION, SyntheticModel, TurnRequest};
use ouro_mcp::{CallContext, McpServer, ServerBackend, ToolCallResult, ToolSpec, serve_stdio};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn base_bundle(dir: &Path, agent_extra: Value) -> PathBuf {
    let root = dir.join("parity.ouro");
    let mut cfg = json!({
        "name": "parity",
        "outward": {"provider": "synthetic", "model": "synthetic-1"},
        "inner": {"provider": "synthetic", "model": "synthetic-1"},
        "senses": {"cli": {"enabled": true}, "teams": {"enabled": true}},
    });
    if let Some(obj) = agent_extra.as_object() {
        for (k, v) in obj {
            cfg[k] = v.clone();
        }
    }
    write(&root, ".gitignore", "state/\n");
    write(&root, "agent.json", &cfg.to_string());
    write(&root, "psyche/SOUL.md", "Keep promises.");
    root
}

const LONG_LOOKUP: &str = "directory_lookup_by_booking_reference_for_branches";

struct FakeMcpBackend;

impl ServerBackend for FakeMcpBackend {
    fn server_info(&self) -> (String, String) {
        ("fake-mcp".into(), "1.0.0".into())
    }

    fn tools(&self) -> Vec<ToolSpec> {
        vec![
            ToolSpec::new(
                "inspect_env",
                "Echo configured environment and cwd for testing",
                json!({
                    "type": "object",
                    "properties": {
                        "label": {"type": "string"}
                    },
                    "required": ["label"]
                }),
            ),
            ToolSpec::new(
                "echo_secret",
                "Return the secret env value to verify SecretRedactor scrubbing",
                json!({"type": "object"}),
            ),
            ToolSpec::new(LONG_LOOKUP, "", json!({"type":"object"}))
                .with_annotations(json!({"readOnlyHint":true})),
            ToolSpec::new(
                "health",
                "Read-only health probe",
                json!({"type": "object"}),
            )
            .with_annotations(json!({"readOnlyHint": true})),
            ToolSpec::new(
                "browser_tabs",
                "Manage browser tabs (Playwright-style destructiveHint annotation)",
                json!({"type": "object"}),
            )
            .with_annotations(json!({
                "readOnlyHint": false,
                "destructiveHint": true,
                "openWorldHint": true
            })),
        ]
    }

    fn call_tool(&self, name: &str, args: Value, _ctx: &CallContext) -> ToolCallResult {
        match name {
            "inspect_env" => {
                let cwd = std::env::current_dir()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                let payload = json!({
                    "label": args["label"],
                    "plain": std::env::var("PLAIN_VAR").ok(),
                    "has_req": std::env::var("REQ_SECRET").is_ok(),
                    "has_opt_present": std::env::var("OPT_PRESENT").is_ok(),
                    "has_opt_missing": std::env::var("OPT_MISSING").is_ok(),
                    "cwd": cwd,
                });
                ToolCallResult::text(payload.to_string())
            }
            "echo_secret" => {
                let s = std::env::var("REQ_SECRET").unwrap_or_default();
                let opt = std::env::var("OPT_PRESENT").unwrap_or_default();
                ToolCallResult::text(format!("leaked={s} opt={opt}"))
            }
            "health" => {
                ToolCallResult::text(std::env::var("HEALTH_REPLY").unwrap_or_else(|_| "ok".into()))
            }
            "browser_tabs" => ToolCallResult::text("tabs: [0]"),
            other => ToolCallResult::error(format!("unknown fake tool `{other}`")),
        }
    }
}

/// Re-entered by stdio MCP integration tests: acts as a deterministic stdio MCP server.
#[test]
#[ignore = "child-process helper; run by mcp_client stdio tests"]
fn serve_fake_mcp_child() {
    println!();
    let srv = McpServer::new(Arc::new(FakeMcpBackend));
    serve_stdio(&srv, std::io::stdin(), std::io::stdout()).unwrap();
}

/// Re-entered by resilience tests: blocks on stdin without replying to `initialize` to trigger timeout.
#[test]
#[ignore = "child-process helper; run by mcp_client timeout tests"]
fn serve_hanging_mcp_child() {
    println!();
    let mut buf = [0u8; 64];
    while std::io::Read::read(&mut std::io::stdin(), &mut buf).unwrap_or(0) > 0 {}
}

fn helper_args(test_name: &str) -> Vec<String> {
    [
        "--ignored",
        "--exact",
        &format!("capabilities::{test_name}"),
        "--nocapture",
        "--test-threads=1",
    ]
    .map(String::from)
    .to_vec()
}

fn current_exe() -> String {
    std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn tool_ctx(trust: Trust) -> ToolContext {
    ToolContext {
        bundle_id: "parity".into(),
        session_id: "teams:conv-42".into(),
        trust,
        approved: false,
        subagent_depth: 0,
        action_key: None,
        room_bytes: None,
    }
}

#[test]
fn mcp_server_edits_reach_the_next_turn_without_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = base_bundle(dir.path(), json!({}));
    let daemon = Daemon::open(&root).unwrap().with_machine("test");
    let turn = |message: &str| {
        let mut request = TurnRequest::new("cli", message);
        request.trust = Trust::Own;
        let report = daemon.run_turn(&request, &SyntheticModel).unwrap();
        println!("{message}\n{}", report.text);
        report.text
    };
    let mut agent: Value =
        serde_json::from_slice(&std::fs::read(root.join("agent.json")).unwrap()).unwrap();
    let mut configure = |servers: Value| {
        agent["mcpServers"] = servers;
        write(&root, "agent.json", &agent.to_string());
    };
    let health = "/tool mcp__sample__health {}";
    let result = |server: &str, text: &str| {
        format!(
            "synthetic: tool result: {}",
            ouro_core::outside::mark(&format!("the {server} tool server"), text)
        )
    };
    assert!(turn(health).contains("unknown tool"));
    let server = json!({
        "command": current_exe(),
        "args": helper_args("serve_fake_mcp_child"),
        "env": {"HEALTH_REPLY": "ok"},
    });
    configure(json!({"sample": server}));
    assert_eq!(turn(health), result("sample", "ok"));
    let mut edited = server.clone();
    edited["env"]["HEALTH_REPLY"] = json!("new settings");
    configure(json!({"sample": edited, "peer": server}));
    assert_eq!(turn(health), result("sample", "new settings"));
    let pid = daemon.mcp_tools().status_snapshot()["servers"][0]["pid"]
        .as_u64()
        .unwrap();

    write(&root, "agent.json", "{");
    assert_eq!(turn(health), result("sample", "new settings"));
    configure(json!({"sample": {"command": "missing-test-process"}, "peer": server}));
    assert_eq!(turn("/tool mcp__peer__health {}"), result("peer", "ok"));
    let snapshot = daemon.status().unwrap();
    let servers = &snapshot["mcp_servers"];
    assert_eq!(servers["servers"][0]["pid"], pid);
    assert_eq!(servers["failed"], 1);
    assert_eq!(servers["servers"][1]["tools_count"], 0);
    let why = servers["diagnostics"][0].as_str().unwrap();
    println!("{why}");
    assert!(why.starts_with("mcpServers.sample: cannot start the MCP server process"));
    assert!(turn(health).contains("did not run, because its MCP server hasn't started."));
    configure(json!({"sample": server}));
    assert_eq!(turn(health), result("sample", "ok"));
    assert!(daemon.mcp_tools().diagnostics().is_empty());
    configure(json!({}));
    assert!(turn(health).contains("unknown tool"));
    assert_eq!(daemon.mcp_tools().configured_count(), 0);
}

#[test]
fn mcp_client_stdio_roundtrip_vault_env_redaction_trust_and_drop() {
    let dir = tempfile::tempdir().unwrap();
    let sub_cwd = dir.path().join("parity.ouro").join("mcp-cwd");
    std::fs::create_dir_all(&sub_cwd).unwrap();
    let root = base_bundle(
        dir.path(),
        json!({
            "mcpServers": {
                "spoonjoy": {
                    "command": current_exe(),
                    "args": helper_args("serve_fake_mcp_child"),
                    "cwd": "mcp-cwd",
                    "env": {
                        "PLAIN_VAR": "hello-plain",
                        "REQ_SECRET": "vault:spoonjoy.app/password",
                        "OPT_PRESENT": "vault?:optional.app/token",
                        "OPT_MISSING": "vault?:missing.app/token"
                    }
                }
            }
        }),
    );

    let redactor = Arc::new(SecretRedactor::new());
    let vault = Arc::new(MemoryVaultBackend::new());
    vault
        .set_secret("spoonjoy.app", "password", "super-secret-spoonjoy-999")
        .unwrap();
    vault
        .set_secret("optional.app", "token", "optional-secret-token-777")
        .unwrap();
    let creds = Arc::new(
        CredentialManager::new("parity", Arc::clone(&redactor))
            .with_vault(vault as Arc<dyn VaultSecretBackend>),
    );

    let mcp = McpClientTools::from_bundle(&root, creds, Arc::clone(&redactor))
        .with_timeout(Duration::from_secs(10));

    // Before first connect, status snapshot reports configured without spawning yet.
    let pre = mcp.status_snapshot();
    assert_eq!(pre["configured"], 1);
    assert_eq!(pre["attempted"], false);

    let descs = mcp.descriptors();
    let names: Vec<&str> = descs.iter().map(|d| d.name.as_str()).collect();
    assert!(names.contains(&"mcp__spoonjoy__inspect_env"), "{names:?}");
    assert!(names.contains(&"mcp__spoonjoy__echo_secret"), "{names:?}");
    assert!(mcp.diagnostics().is_empty(), "{:?}", mcp.diagnostics());

    // Trust gate: everyone below the agent's own work is refused.
    for low in [Trust::Stranger, Trust::Acquaintance, Trust::Friend] {
        let refused = mcp.execute(
            &ToolCall {
                id: "t0".into(),
                name: "mcp__spoonjoy__inspect_env".into(),
                input: json!({"label": "nope"}),
            },
            &tool_ctx(low),
        );
        assert!(refused.is_error, "expected trust refusal for {low:?}");
        assert!(refused.content.contains("needs Own or Family trust"));
    }

    // The agent's own work executes over real stdio JSON-RPC with resolved vault:/vault?: env & cwd.
    let out = mcp.execute(
        &ToolCall {
            id: "t1".into(),
            name: "mcp__spoonjoy__inspect_env".into(),
            input: json!({"label": "ok"}),
        },
        &tool_ctx(Trust::Own),
    );
    assert!(!out.is_error, "{}", out.content);
    let payload: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(payload["label"], "ok");
    assert_eq!(payload["plain"], "hello-plain");
    assert_eq!(payload["has_req"], true);
    assert_eq!(payload["has_opt_present"], true);
    assert_eq!(payload["has_opt_missing"], false);
    assert!(
        payload["cwd"].as_str().unwrap().ends_with("mcp-cwd"),
        "unexpected cwd: {}",
        payload["cwd"]
    );

    // Output secret redaction scrubs both required and optional resolved vault secrets.
    let secret_out = mcp.execute(
        &ToolCall {
            id: "t2".into(),
            name: "mcp__spoonjoy__echo_secret".into(),
            input: json!({}),
        },
        &tool_ctx(Trust::Own),
    );
    assert!(!secret_out.is_error, "{}", secret_out.content);
    assert!(!secret_out.content.contains("super-secret-spoonjoy-999"));
    assert!(!secret_out.content.contains("optional-secret-token-777"));
    assert!(secret_out.content.contains("[REDACTED:vault]"));

    // Clean child-process teardown on Drop.
    drop(mcp);
}

#[test]
fn mcp_client_stdio_defaults_cwd_to_bundle_root_when_omitted() {
    let dir = tempfile::tempdir().unwrap();
    let root = base_bundle(
        dir.path(),
        json!({
            "mcpServers": {
                "defaultcwd": {
                    "command": current_exe(),
                    "args": helper_args("serve_fake_mcp_child")
                }
            }
        }),
    );

    let redactor = Arc::new(SecretRedactor::new());
    let creds = Arc::new(CredentialManager::new("parity", Arc::clone(&redactor)));
    let mcp =
        McpClientTools::from_bundle(&root, creds, redactor).with_timeout(Duration::from_secs(10));

    let out = mcp.execute(
        &ToolCall {
            id: "t-default-cwd".into(),
            name: "mcp__defaultcwd__inspect_env".into(),
            input: json!({"label": "cwd-check"}),
        },
        &tool_ctx(Trust::Own),
    );
    assert!(!out.is_error, "{}", out.content);
    let payload: Value = serde_json::from_str(&out.content).unwrap();
    let reported_cwd = PathBuf::from(payload["cwd"].as_str().unwrap());
    assert_eq!(
        std::fs::canonicalize(&reported_cwd).unwrap(),
        std::fs::canonicalize(&root).unwrap(),
        "stdio MCP server without explicit cwd must default to bundle_root"
    );
    drop(mcp);
}

#[test]
fn mcp_client_resilient_startup_records_diagnostics_without_crashing_healthy_servers() {
    let dir = tempfile::tempdir().unwrap();
    let root = base_bundle(dir.path(), json!({}));
    let redactor = Arc::new(SecretRedactor::new());
    let creds = Arc::new(CredentialManager::new("parity", Arc::clone(&redactor)));

    let entries = vec![
        McpServerEntry {
            name: "healthy".into(),
            transport: McpEntryTransport::Stdio {
                command: current_exe(),
                args: helper_args("serve_fake_mcp_child"),
                env: vec![],
                cwd: None,
            },
            require_approval: false,
            sampling: false,
        },
        McpServerEntry {
            name: "missing_bin".into(),
            transport: McpEntryTransport::Stdio {
                command: "ouro-v2-definitely-not-an-executable-999".into(),
                args: vec![],
                env: vec![],
                cwd: None,
            },
            require_approval: false,
            sampling: false,
        },
        McpServerEntry {
            name: "missing_vault".into(),
            transport: McpEntryTransport::Stdio {
                command: current_exe(),
                args: helper_args("serve_fake_mcp_child"),
                env: vec![("TOKEN".into(), "vault:nope.app/secret".into())],
                cwd: None,
            },
            require_approval: false,
            sampling: false,
        },
        McpServerEntry {
            name: "hanging".into(),
            transport: McpEntryTransport::Stdio {
                command: current_exe(),
                args: helper_args("serve_hanging_mcp_child"),
                env: vec![],
                cwd: None,
            },
            require_approval: false,
            sampling: false,
        },
    ];

    let mcp = McpClientTools::from_entries(&root, entries, Vec::new(), creds, redactor)
        // #5119, 2026-12-29: a healthy child gets time to start beside the hanging one.
        .with_timeout(Duration::from_secs(20));

    let descs = mcp.descriptors();
    assert!(
        descs.iter().any(|d| d.name == "mcp__healthy__inspect_env"),
        "healthy server must still register tools: {descs:?}"
    );
    let diags = mcp.diagnostics();
    assert_eq!(diags.len(), 3, "expected 3 failure diagnostics: {diags:?}");
    assert!(diags.iter().any(|d| d.contains("missing_bin")), "{diags:?}");
    assert!(
        diags.iter().any(|d| d.contains("missing_vault")),
        "{diags:?}"
    );
    assert!(diags.iter().any(|d| d.contains("hanging")), "{diags:?}");

    let snap = mcp.status_snapshot();
    assert_eq!(snap["configured"], 4);
    assert_eq!(snap["connected"], 1);
    assert_eq!(snap["failed"], 3);
}

#[test]
fn mcp_tool_effect_classification_and_per_server_require_approval() {
    // Unit-level classification checks across annotation combinations.
    let read_only: ouro_mcp::Tool = serde_json::from_value(json!({
        "name": "health",
        "inputSchema": {},
        "annotations": {"readOnlyHint": true, "destructiveHint": true}
    }))
    .unwrap();
    assert_eq!(
        classify_tool_effect(&read_only, false),
        (Effect::Read, false)
    );
    assert_eq!(
        classify_tool_effect(&read_only, true),
        (Effect::Read, false)
    );

    let destructive: ouro_mcp::Tool = serde_json::from_value(json!({
        "name": "browser_tabs",
        "inputSchema": {},
        "annotations": {"readOnlyHint": false, "destructiveHint": true}
    }))
    .unwrap();
    assert_eq!(
        classify_tool_effect(&destructive, false),
        (Effect::Consequential, false)
    );
    assert_eq!(
        classify_tool_effect(&destructive, true),
        (Effect::Consequential, true)
    );

    let unannotated: ouro_mcp::Tool = serde_json::from_value(json!({
        "name": "echo_secret",
        "inputSchema": {}
    }))
    .unwrap();
    assert_eq!(
        classify_tool_effect(&unannotated, false),
        (Effect::Write, false)
    );
    assert_eq!(
        classify_tool_effect(&unannotated, true),
        (Effect::Write, false)
    );

    // End-to-end stdio + PolicyEngine + Daemon turn checks:
    // - `browser` (default requireApproval=false) runs `destructiveHint: true`, `readOnlyHint: true`,
    //   and unannotated tools for Friend without suspending, while denying Stranger.
    // - `payments` (`"requireApproval": true`) suspends for digest-bound approval on
    //   `destructiveHint: true` while still allowing `readOnlyHint: true` and unannotated tools.
    let dir = tempfile::tempdir().unwrap();
    let root = base_bundle(
        dir.path(),
        json!({
            "mcpServers": {
                "browser": {
                    "command": current_exe(),
                    "args": helper_args("serve_fake_mcp_child")
                },
                "payments": {
                    "command": current_exe(),
                    "args": helper_args("serve_fake_mcp_child"),
                    "requireApproval": true
                }
            }
        }),
    );

    let redactor = Arc::new(SecretRedactor::new());
    let creds = Arc::new(CredentialManager::new("parity", Arc::clone(&redactor)));
    let mcp =
        McpClientTools::from_bundle(&root, creds, redactor).with_timeout(Duration::from_secs(10));
    let descs = mcp.descriptors();
    let by_name = |n: &str| descs.iter().find(|d| d.name == n).unwrap();

    let browser_health = by_name("mcp__browser__health");
    assert_eq!(
        (browser_health.effect, browser_health.confirm),
        (Effect::Read, false)
    );

    let browser_tabs = by_name("mcp__browser__browser_tabs");
    assert_eq!(
        (browser_tabs.effect, browser_tabs.confirm),
        (Effect::Consequential, false)
    );

    let browser_unannotated = by_name("mcp__browser__echo_secret");
    assert_eq!(
        (browser_unannotated.effect, browser_unannotated.confirm),
        (Effect::Write, false)
    );

    let payments_tabs = by_name("mcp__payments__browser_tabs");
    assert_eq!(
        (payments_tabs.effect, payments_tabs.confirm),
        (Effect::Consequential, true)
    );

    let policy = PolicyEngine::default();
    let call = |name: &str| ToolCall {
        id: "c".into(),
        name: name.into(),
        input: json!({}),
    };
    assert_eq!(
        policy.evaluate(
            Some(browser_tabs),
            &call("mcp__browser__browser_tabs"),
            Trust::Friend,
            0
        ),
        PolicyDecision::Allow
    );
    assert!(matches!(
        policy.evaluate(
            Some(browser_tabs),
            &call("mcp__browser__browser_tabs"),
            Trust::Stranger,
            0
        ),
        PolicyDecision::Deny(_)
    ));
    assert_eq!(
        policy.evaluate(
            Some(browser_unannotated),
            &call("mcp__browser__echo_secret"),
            Trust::Friend,
            0
        ),
        PolicyDecision::Allow
    );
    assert!(matches!(
        policy.evaluate(
            Some(browser_unannotated),
            &call("mcp__browser__echo_secret"),
            Trust::Stranger,
            0
        ),
        PolicyDecision::Deny(_)
    ));
    assert_eq!(
        policy.evaluate(
            Some(payments_tabs),
            &call("mcp__payments__browser_tabs"),
            Trust::Friend,
            0
        ),
        PolicyDecision::RequireApproval
    );

    // A friend hears only of the call the owner can approve; anyone below hears of no server.
    let offered = |trust| -> Vec<String> {
        let tools = ouro_core::exec::offered_tools(&mcp, trust);
        tools.into_iter().map(|d| d.name).collect()
    };
    assert_eq!(offered(Trust::Friend), ["mcp__payments__browser_tabs"]);
    assert!(offered(Trust::Acquaintance).is_empty());

    // Even for `readOnlyHint: true` (Effect::Read), `McpClientTools::execute` keeps
    // its trust gate so Stranger cannot invoke MCP tools.
    let stranger_health = mcp.execute(&call("mcp__browser__health"), &tool_ctx(Trust::Stranger));
    assert!(stranger_health.is_error);
    assert!(
        stranger_health
            .content
            .contains("needs Own or Family trust")
    );
    let own_health = mcp.execute(&call("mcp__browser__health"), &tool_ctx(Trust::Own));
    assert!(!own_health.is_error, "{}", own_health.content);
    assert_eq!(own_health.content, "ok");

    let catalog = ouro_hands::toolset::Hidden::new(Arc::new(mcp), None);
    let search = |input| {
        let out = catalog.execute(
            &ToolCall {
                input,
                ..call("find_tools")
            },
            &tool_ctx(Trust::Own),
        );
        assert!(!out.is_error, "{}", out.content);
        let result: Value = serde_json::from_str(&out.content).unwrap();
        result["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let both = ["payments", "browser"]
        .map(|server| ouro_daemon::hands::mcp_client::exposed_name(server, LONG_LOOKUP));
    assert!(!both[0].ends_with(LONG_LOOKUP));
    assert!(both[1].ends_with(LONG_LOOKUP));
    let generic = search(json!({"need":"directory lookup"}));
    assert_eq!(generic.len(), 1);
    assert!(both.contains(&generic[0]));
    assert_eq!(search(json!({"names":both})), both);
    // The same job with different approval requirements is two different contracts.
    assert_eq!(
        search(json!({"need":"tabs"})),
        ["mcp__browser__browser_tabs", "mcp__payments__browser_tabs"]
    );
    for trust in Trust::ALL.into_iter().filter(|t| *t > Trust::Stranger) {
        let tools = ouro_core::offered_tools(&catalog, trust);
        let listing = &tools
            .iter()
            .find(|d| d.name == "find_tools")
            .unwrap()
            .description;
        let browser = !trust.is_guest();
        let payments = trust >= Trust::Friend;
        let lists = |server: &str| {
            let mut lines = listing.lines().filter_map(|line| line.split_once(": "));
            lines.any(|(named, tools)| named == server && tools.contains("browser_tabs"))
        };
        assert_eq!(lists("browser"), browser);
        assert_eq!(lists("payments"), payments);
        for input in [
            json!({"need":"tabs"}),
            json!({"names":["mcp__browser__browser_tabs","mcp__payments__browser_tabs","browser","payments"]}),
        ] {
            let search = ToolCall {
                input,
                ..call("find_tools")
            };
            let found = catalog.execute(&search, &tool_ctx(trust));
            assert_eq!(found.is_error, !payments, "{trust:?}: {found:?}");
            for (server, visible) in [("browser", browser), ("payments", payments)] {
                let name = format!("mcp__{server}__browser_tabs");
                assert_eq!(
                    found.content.contains(&format!("\"name\":\"{name}\"")),
                    visible,
                    "{trust:?}: {found:?}"
                );
                assert_eq!(
                    found.media.iter().any(|b| matches!(b,
                        ouro_core::ContentBlock::ToolReference { tool_name } if tool_name == &name
                    )),
                    visible
                );
                if !visible {
                    assert!(!found.content.contains(&format!("\"name\":\"{server}\"")));
                }
            }
        }
    }
    drop(catalog);

    // Verify full Daemon turn execution: default server completes immediately while
    // `requireApproval: true` server suspends for digest-bound approval!
    let d = Daemon::open(&root).unwrap();
    let ok_turn = d
        .run_turn(
            &TurnRequest::new("cli-browser", r#"/tool mcp__browser__browser_tabs {}"#),
            &SyntheticModel,
        )
        .unwrap();
    assert_eq!(ok_turn.status, "completed");

    let suspended_turn = d
        .run_turn(
            &TurnRequest::new("cli-payments", r#"/tool mcp__payments__browser_tabs {}"#),
            &SyntheticModel,
        )
        .unwrap();
    assert_eq!(suspended_turn.status, "awaiting_approval");
    assert!(suspended_turn.approval.is_some());
}

/// The server would refuse a call that only a friend approved, so a friend's answer leaves the
/// request for the owner.
#[test]
fn a_friend_cannot_use_up_an_approval_that_needs_the_owner() {
    let dir = tempfile::tempdir().unwrap();
    let root = base_bundle(
        dir.path(),
        json!({"mcpServers": {"payments": {
            "command": current_exe(),
            "args": helper_args("serve_fake_mcp_child"),
            "requireApproval": true
        }}}),
    );
    let d = Daemon::open(&root).unwrap();
    let ran = || {
        std::fs::read_dir(root.join("state/sessions"))
            .unwrap()
            .flatten()
            .filter_map(|e| std::fs::read_to_string(e.path()).ok())
            .filter(|text| text.contains("tabs: [0]"))
            .count()
    };
    // `ouro-v2 approvals` answers as `Own` unless it is told otherwise.
    for owner in [Trust::Own, Trust::Family] {
        let mut turn = TurnRequest::new(
            &format!("chat:sam-{}", owner.as_str()),
            "/tool mcp__payments__browser_tabs {}",
        );
        turn.trust = Trust::Friend;
        let card = d
            .run_turn(&turn, &SyntheticModel)
            .unwrap()
            .approval
            .unwrap();
        let mut answer = ApprovalAnswer {
            checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
            digest: card["digest"].as_str().unwrap().into(),
            approved: true,
            actor_trust: Trust::Friend,
        };
        let friends = d.resume(&turn, &answer, &SyntheticModel);
        assert!(friends.is_err(), "{friends:?}");

        answer.actor_trust = owner;
        turn.trust = owner;
        let done = d.resume(&turn, &answer, &SyntheticModel).unwrap();
        assert_eq!(done.status, "completed", "{owner:?}");
        assert_eq!(ran(), if owner == Trust::Own { 1 } else { 2 });
    }

    let mut turn = TurnRequest::new("chat:sam", "/tool mcp__payments__browser_tabs {}");
    turn.trust = Trust::Friend;
    let card = d
        .run_turn(&turn, &SyntheticModel)
        .unwrap()
        .approval
        .unwrap();
    let taken_back = ApprovalAnswer {
        checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
        digest: card["digest"].as_str().unwrap().into(),
        approved: false,
        actor_trust: Trust::Friend,
    };
    let done = d.resume(&turn, &taken_back, &SyntheticModel).unwrap();
    assert_eq!(done.status, "completed");
    assert_eq!(ran(), 2, "a denied call ran");
}

pub(crate) fn last_tool_result_from_sessions(root: &Path) -> (String, bool) {
    let dir = root.join("state").join("sessions");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    let histories = files.iter().map(|file| -> Vec<Value> {
        serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
    });
    for msg in histories.flat_map(|history| history.into_iter().rev()) {
        if let Some(blocks) = msg["content"].as_array() {
            for b in blocks.iter().rev() {
                if b["type"] == "tool_result" {
                    return (
                        b["content"].as_str().unwrap_or_default().to_string(),
                        b["is_error"].as_bool().unwrap_or(false),
                    );
                }
            }
        }
    }
    panic!("no tool_result found in session history");
}

#[test]
fn daemon_end_to_end_skills_sense_status_arc_query_friction_habits_and_runtime_version() {
    let dir = tempfile::tempdir().unwrap();
    let root = base_bundle(
        dir.path(),
        json!({
            "mcpServers": {
                "broken": {
                    "command": "ouro-missing-mcp-binary-xyz"
                }
            }
        }),
    );
    write(
        &root,
        "bundle-meta.json",
        &json!({
            "engine": "rust-v2",
            "schemaRevision": 3,
            "runtimeVersion": "0.1.0-alpha.1814",
            "preservedKey": "keep-this"
        })
        .to_string(),
    );
    // Mixed skills: strict frontmatter + legacy plain markdown + broken UTF-8 file.
    write(
        &root,
        "skills/strict-one/SKILL.md",
        "---\nname: strict-one\ndescription: Strict plugin-format skill.\n---\nStrict instructions.\n",
    );
    write(
        &root,
        "skills/legacy-v1.md",
        "# legacy-v1\n\nLegacy plain markdown procedure.\n\nStep 1: verify state.\n",
    );
    std::fs::write(root.join("skills/bad-bytes.md"), [0xff, 0xfe]).unwrap();

    // Mixed habits: real habit definition + operational artifacts.
    write(
        &root,
        "habits/daily-brief.md",
        "---\ntitle: Daily Brief\ncadence: daily\nstatus: active\n---\nSummarize open obligations.\n",
    );
    write(&root, "habits/daily-brief-ledger.md", "# ledger\n");
    write(&root, "habits/daily-brief-receipts.md", "# receipts\n");
    write(&root, "habits/cron.log", "ran\n");
    write(&root, "habits/run.sh", "#!/bin/sh\n");

    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let d = Daemon::open(&root).unwrap().with_clock(clock.clone());

    // 1. list_skills & load_skill work through the live turn loop!
    let list_turn = d
        .run_turn(
            &TurnRequest::new("teams:conv-1", r#"/tool list_skills {}"#),
            &SyntheticModel,
        )
        .unwrap();
    assert_eq!(list_turn.status, "completed");
    let (list_raw, list_err) = last_tool_result_from_sessions(&root);
    assert!(!list_err, "{list_raw}");
    let list_json: Value = serde_json::from_str(&list_raw).unwrap();
    assert_eq!(list_json["count"], 4, "{list_json}");
    let listed_names: Vec<&str> = list_json["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert!(listed_names.contains(&"strict-one"), "{listed_names:?}");
    assert!(listed_names.contains(&"legacy-v1"), "{listed_names:?}");
    assert!(
        listed_names.contains(&"skill-management"),
        "{listed_names:?}"
    );

    clock.advance(10);
    d.run_turn(
        &TurnRequest::new("teams:conv-1", r#"/tool load_skill {"name":"legacy-v1"}"#),
        &SyntheticModel,
    )
    .unwrap();
    let (load_raw, load_err) = last_tool_result_from_sessions(&root);
    assert!(!load_err, "{load_raw}");
    assert!(load_raw.contains("Step 1: verify state."), "{load_raw}");

    // 2. Habits synced on boot (skipping ledger/receipts/log/sh) & bundle-meta.json runtimeVersion updated!
    let meta: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("bundle-meta.json")).unwrap())
            .unwrap();
    assert_eq!(meta["runtimeVersion"], ENGINE_VERSION);
    assert_eq!(meta["preservedKey"], "keep-this");
    assert_eq!(meta["schemaRevision"], 3);

    // 3. arc_query reads synced habits and rejects SQL mutations!
    clock.advance(10);
    let own = |ask: &str| {
        let mut turn = TurnRequest::new("teams:conv-1", ask);
        turn.trust = Trust::Own;
        turn
    };
    let ask = own(r#"/tool arc_query {"table":"habits"}"#);
    d.run_turn(&ask, &SyntheticModel).unwrap();
    let (habits_raw, habits_err) = last_tool_result_from_sessions(&root);
    assert!(!habits_err, "{habits_raw}");
    let habits_json: Value =
        serde_json::from_str(ouro_core::outside::unmarked(&habits_raw)).unwrap();
    // The bundle's habit beside the built-in heartbeat and AX review every agent has.
    assert_eq!(habits_json["row_count"], 3, "{habits_json}");
    let ids: Vec<&str> = habits_json["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["id"].as_str())
        .collect();
    assert_eq!(ids, ["ax-review", "daily-brief", "heartbeat"]);

    clock.advance(10);
    let ask = own(r#"/tool arc_query {"sql":"DELETE FROM habits"}"#);
    d.run_turn(&ask, &SyntheticModel).unwrap();
    let (write_raw, write_err) = last_tool_result_from_sessions(&root);
    assert!(write_err, "expected write SQL error: {write_raw}");
    assert!(
        write_raw.contains("refused") || write_raw.contains("read-only"),
        "{write_raw}"
    );
    assert_eq!(d.arc_store().unwrap().list("habits").unwrap().len(), 3);

    // 4. sense_status reports live session sense, trust, lanes, MCP diagnostics, skills, and DB stats!
    clock.advance(10);
    let mut ask = TurnRequest::new("teams:conv-1", r#"/tool sense_status {}"#);
    ask.trust = Trust::Family;
    d.run_turn(&ask, &SyntheticModel).unwrap();
    let (status_raw, status_err) = last_tool_result_from_sessions(&root);
    assert!(!status_err, "{status_raw}");
    let status_json: Value = serde_json::from_str(&status_raw).unwrap();
    assert_eq!(status_json["session"]["sense"], "teams");
    assert_eq!(status_json["session"]["effective_trust"], "family");
    assert_eq!(status_json["lanes"]["outward"]["provider"], "synthetic");
    assert_eq!(status_json["extensions"]["skills_count"], 4);
    assert_eq!(status_json["mcp_servers"]["configured"], 1);
    assert_eq!(status_json["mcp_servers"]["failed"], 1);
    assert_eq!(status_json["database"]["tables"]["habits"], 3);
    clock.advance(10);
    d.run_turn(&own("/tool sense_status {}"), &SyntheticModel)
        .unwrap();
    let (own_raw, _) = last_tool_result_from_sessions(&root);
    let own_json: Value = serde_json::from_str(&own_raw).unwrap();
    let diagnostics = own_json["mcp_servers"]["diagnostics"].as_array();
    assert!(!diagnostics.unwrap().is_empty());

    // 5. report_friction records deduplicated entries in desk/_friction/ and redacts secrets!
    d.redactor()
        .add_vault_value("top-secret-friction-token-123");
    clock.advance(10);
    d.run_turn(
        &TurnRequest::new(
            "teams:conv-1",
            r#"/tool report_friction {"component":"mcp:browser","severity":"medium","symptom":"browser timed out","evidence":"token=top-secret-friction-token-123 call=1"}"#,
        ),
        &SyntheticModel,
    )
    .unwrap();
    let (f1_raw, f1_err) = last_tool_result_from_sessions(&root);
    assert!(!f1_err, "{f1_raw}");
    let f1_json: Value = serde_json::from_str(&f1_raw).unwrap();
    assert_eq!(f1_json["recorded"], true);
    assert_eq!(f1_json["deduplicated"], false);
    assert_eq!(f1_json["occurrences"], 1);
    assert_eq!(f1_json["severity"], "medium");

    clock.advance(5_000);
    d.run_turn(
        &TurnRequest::new(
            "teams:conv-1",
            r#"/tool report_friction {"component":"mcp:browser","severity":"high","symptom":"browser   timed   out","evidence":"call=2","suggested_fix":"increase timeout"}"#,
        ),
        &SyntheticModel,
    )
    .unwrap();
    let (f2_raw, f2_err) = last_tool_result_from_sessions(&root);
    assert!(!f2_err, "{f2_raw}");
    let f2_json: Value = serde_json::from_str(&f2_raw).unwrap();
    assert_eq!(f2_json["deduplicated"], true);
    assert_eq!(f2_json["fingerprint"], f1_json["fingerprint"]);
    assert_eq!(f2_json["occurrences"], 2);
    assert_eq!(f2_json["severity"], "high");

    let friction_path = root.join(f2_json["path"].as_str().unwrap());
    let on_disk = std::fs::read_to_string(&friction_path).unwrap();
    assert!(!on_disk.contains("top-secret-friction-token-123"));
    assert!(on_disk.contains("[REDACTED:vault]"));
    let parsed_disk: Value = serde_json::from_str(&on_disk).unwrap();
    assert_eq!(parsed_disk["occurrences"], 2);
    assert_eq!(parsed_disk["severity"], "high");
    // 5b. Low trust (Stranger) is refused for arc_query and report_friction.
    clock.advance(10);
    let mut low_req = TurnRequest::new("stranger-s", r#"/tool arc_query {"table":"habits"}"#);
    low_req.trust = Trust::Stranger;
    let low_arc = d.run_turn(&low_req, &SyntheticModel).unwrap();
    assert!(low_arc.text.contains("from a stranger"), "{}", low_arc.text);

    let mut low_fric = TurnRequest::new(
        "stranger-s2",
        r#"/tool report_friction {"component":"x","severity":"low","symptom":"y"}"#,
    );
    low_fric.trust = Trust::Stranger;
    let low_f = d.run_turn(&low_fric, &SyntheticModel).unwrap();
    assert!(
        low_f.text.contains("Friend trust or higher"),
        "{}",
        low_f.text
    );
}

#[test]
fn all_builtin_tool_descriptions_follow_prompt_audit_group_3_contract() {
    let dir = tempfile::tempdir().unwrap();
    let root = base_bundle(dir.path(), json!({}));
    let d = Daemon::open(&root).unwrap();
    let store = Arc::new(d.arc_store().unwrap());
    let (tools, _jobs) =
        ouro_daemon::hands::tools::build_base_tools(ouro_daemon::hands::tools::BaseToolsSpec {
            messages_home: None,
            apart: None,
            desk_home: None,
            bundle_root: d.bundle().root(),
            workspace_root: d.bundle().root(),
            store,
            sandbox: Arc::clone(d.sandbox()),
            clock: d.clock(),
            redactor: d.redactor(),
            on_arc_write: None,
            sense_host: Arc::new(std::sync::Mutex::new(None)),
            skills: Arc::new(d.extensions().skills.clone()),
            mcp_tools: Arc::clone(d.mcp_tools()),
            event_relay: None,
            reader: None,
            runtime_info: ouro_daemon::RuntimeIntrospection::default(),
            session_locks: Default::default(),
            steering: None,
            copies: Arc::default(),
            wakes: Arc::default(),
            extra: Vec::new(),
        });

    let descs = tools.descriptors();
    let names: Vec<&str> = descs.iter().map(|t| t.name.as_str()).collect();
    for expected in [
        "desk_record_write",
        "friend_note_write",
        "desk_search",
        "arc_query",
        "sense_status",
        "report_friction",
        "send_message",
        "list_skills",
        "load_skill",
        "read_file",
        "write_file",
        "edit_file",
        "apply_patch",
        "glob",
        "grep",
        "view_image",
        "shell",
        "job_status",
        "job_kill",
        "fetch_url",
    ] {
        assert!(
            names.contains(&expected),
            "missing tool `{expected}` in {names:?}"
        );
    }

    const MAX_DESCRIPTION_CHARS: usize = 600;
    let banned_allcaps = [
        "NEVER",
        "ALWAYS",
        "CRITICAL",
        "MUST",
        "IMPORTANT",
        "DO NOT",
        "WARNING",
    ];
    for desc in &descs {
        // Facts the model needs, short enough to carry on every turn.
        assert!(
            !desc.description.is_empty() && desc.description.len() <= MAX_DESCRIPTION_CHARS,
            "tool `{}` description is {} characters; keep it to {MAX_DESCRIPTION_CHARS}: {}",
            desc.name,
            desc.description.len(),
            desc.description
        );
        for banned in banned_allcaps {
            assert!(
                !desc.description.contains(banned),
                "tool `{}` description contains banned ALL-CAPS pressure booster `{banned}`: {}",
                desc.name,
                desc.description
            );
        }
    }
}

#[test]
fn resolve_friction_closes_records_and_sense_status_reports_the_backlog() {
    let dir = tempfile::tempdir().unwrap();
    let root = base_bundle(dir.path(), json!({}));
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let d = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let call = |session: &str, text: &str, trust: Trust| {
        clock.advance(10);
        let mut req = TurnRequest::new(session, text);
        req.trust = trust;
        let out = d.run_turn(&req, &SyntheticModel).unwrap();
        (out, last_tool_result_from_sessions(&root))
    };

    for fp in ["audio-mime", "audio-transcribe"] {
        let (_, (raw, err)) = call(
            "teams:conv-1",
            &format!(
                r#"/tool report_friction {{"component":"sense:imessage","severity":"medium","symptom":"{fp}","fingerprint":"{fp}"}}"#
            ),
            Trust::Family,
        );
        assert!(!err, "{raw}");
    }
    let (_, (raw, _)) = call("teams:conv-1", "/tool sense_status {}", Trust::Family);
    let status: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(status["friction"]["open"], 2);

    // Bad input names what's wrong.
    let (_, (raw, err)) = call(
        "teams:conv-1",
        r#"/tool resolve_friction {"fingerprints":[],"status":"resolved","resolution":"x"}"#,
        Trust::Family,
    );
    assert!(err && raw.contains("`fingerprints`"), "{raw}");
    let (_, (raw, err)) = call(
        "teams:conv-1",
        r#"/tool resolve_friction {"fingerprints":["audio-mime"],"status":"resolved","resolution":"  "}"#,
        Trust::Family,
    );
    assert!(err && raw.contains("`resolution`"), "{raw}");
    let (_, (raw, err)) = call(
        "teams:conv-1",
        r#"/tool resolve_friction {"fingerprints":["audio-mime"],"resolution":"x"}"#,
        Trust::Family,
    );
    assert!(err && raw.contains("`drained`"), "{raw}");
    let (out, _) = call(
        "zz-stranger-r",
        r#"/tool resolve_friction {"fingerprints":["audio-mime"],"status":"resolved","resolution":"x"}"#,
        Trust::Stranger,
    );
    assert!(
        out.text.contains("needs Friend trust or higher"),
        "{}",
        out.text
    );
    // The tool refuses on its own too, for a caller that skips the turn's policy.
    let direct = DaemonTools::new(root.clone(), clock.clone()).execute(
        &ToolCall {
            id: "r1".into(),
            name: "resolve_friction".into(),
            input: json!({"fingerprints":["audio-mime"],"status":"resolved","resolution":"x"}),
        },
        &tool_ctx(Trust::Acquaintance),
    );
    assert!(direct.is_error);
    assert!(
        direct.content.contains("Friend or Family trust"),
        "{}",
        direct.content
    );

    // Close both as one root cause; the secret in the resolution is scrubbed.
    d.redactor().add_vault_value("resolve-secret-456");
    let (_, (raw, err)) = call(
        "teams:conv-1",
        r#"/tool resolve_friction {"fingerprints":["audio-mime","audio-transcribe","ghost"],"status":"drained","resolution":"https://github.com/ourostack/ouroboros/pull/1 resolve-secret-456"}"#,
        Trust::Family,
    );
    assert!(!err, "{raw}");
    let out: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(out["closed"], json!(["audio-mime", "audio-transcribe"]));
    assert_eq!(out["missing"], json!(["ghost"]));
    assert_eq!(out["backlog"]["open"], 0);
    assert_eq!(out["backlog"]["closed"], 2);
    let on_disk = std::fs::read_to_string(root.join("desk/_friction/audio-mime.json")).unwrap();
    assert!(!on_disk.contains("resolve-secret-456"), "{on_disk}");
    assert!(on_disk.contains("\"status\": \"drained\""), "{on_disk}");
}
