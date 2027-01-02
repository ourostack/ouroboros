//! `ouro-v2 mcp list`, `mcp call` and `mcp updates`: the agent's MCP servers, Desk's among
//! them, from a shell.
//!
//! List and call start servers of their own and stop them before they end. A running daemon keeps
//! the ones its turns use, which may hold state in the middle of a turn, and the notes it leaves
//! about their failures.

use crate::ax::{
    AxEffect, AxErrorShape, AxRef, EXIT_ERROR, EXIT_USAGE, OutcomeBuilder, Postcondition,
    did_you_mean, one_line,
};
use crate::memory_cli::{CLI_SESSION, agent_ref, count, finish, shell_word};
use crate::{ExecResult, Parsed, arg, failure, flag};
use ouro_core::hooks::{HookEvent, Hooks};
use ouro_core::turn::with_hook_context;
use ouro_core::{CancelToken, ToolCall, ToolContext, ToolExecutor, ToolOutcome, Trust};
use ouro_daemon::Daemon;
use ouro_daemon::hands::mcp_client::{ListedTool, McpClientTools};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const LIST: &str = "mcp list";
const CALL: &str = "mcp call";
const UPDATES: &str = "mcp updates";

/// 30 s: Claude 12-24, for a big desk on a slow disk; guess, not measured. A small one took under
/// a second, and Desk itself holds other calls for 10 s while it starts.
const DESK_STARTS_WITHIN: Duration = Duration::from_secs(30);
const ASK_DESK_AGAIN: Duration = Duration::from_millis(250);

/// The session a call is made in: one for each chat whose shell runs it, by the id Ouro gives
/// that shell. So what one chat was shown doesn't count as shown to another.
fn caller(chat: Option<String>) -> String {
    match chat.filter(|id| !id.is_empty()) {
        Some(id) => format!("{CLI_SESSION}:{id}"),
        None => CLI_SESSION.into(),
    }
}

/// The agent as `ouro` looks it up: by its bundle's folder.
fn agent_name(daemon: &Daemon) -> String {
    let stem = daemon.bundle().root().file_stem().unwrap_or_default();
    shell_word(&stem.to_string_lossy())
}

fn on_agent(daemon: &Daemon) -> String {
    format!(" --agent {}", agent_name(daemon))
}

/// Why each server that isn't up isn't, by name.
fn down(tools: &McpClientTools) -> Vec<(String, String)> {
    let status = tools.status_snapshot();
    let servers = status["servers"].as_array().cloned().unwrap_or_default();
    let why = |server: &Value| {
        ["error", "last_error"]
            .iter()
            .find_map(|key| server[*key].as_str())
            .unwrap_or("it did not start")
            .to_string()
    };
    servers
        .iter()
        .filter(|server| server["connected"] != true)
        .map(|server| {
            (
                server["name"].as_str().unwrap_or_default().into(),
                why(server),
            )
        })
        .collect()
}

/// Why this agent has no Desk server, and what to do about it.
fn no_desk(daemon: &Daemon) -> Option<(String, String)> {
    let on = on_agent(daemon);
    match daemon.desk() {
        Some(_) if !daemon.bundle().root().join("desk").is_dir() => Some((
            "the agent has no desk folder yet".into(),
            format!("run `ouro up{on}`, which makes it, then retry"),
        )),
        None if !daemon.bundle().agent.desk => Some((
            "Desk is off for this agent (`desk` is false in agent.json)".into(),
            "take that line out of agent.json to give the agent its desk".into(),
        )),
        _ => None,
    }
}

/// `text, limit?`: a tool's arguments, the optional ones marked.
fn arguments(schema: &Value) -> String {
    let needed = |name: &str| {
        schema["required"]
            .as_array()
            .is_some_and(|all| all.iter().any(|n| n == name))
    };
    let names = schema["properties"].as_object().into_iter().flatten();
    names
        .map(|(name, _)| match needed(name) {
            true => name.clone(),
            false => format!("{name}?"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn list(daemon: &Daemon, agent: &str) -> ExecResult {
    let (entries, diagnostics) = daemon.mcp_entries();
    let names: Vec<String> = entries.iter().map(|entry| entry.name.clone()).collect();
    let tools = daemon.own_mcp_client(entries, diagnostics.clone());
    let listed = tools.listed_tools();
    let down = down(&tools);
    let mut lines = Vec::new();
    let mut servers = Vec::new();
    for name in &names {
        let own: Vec<&ListedTool> = listed.iter().filter(|tool| tool.server == *name).collect();
        let why = down.iter().find(|(n, _)| n == name).map(|(_, why)| why);
        lines.push(format!("[{name}]"));
        lines.extend(why.map(|why| format!("  did not start: {}", one_line(why))));
        lines.extend(own.iter().map(|tool| {
            let asks = match tool.needs_approval {
                true => " (needs approval)",
                false => "",
            };
            let takes = arguments(&tool.input_schema);
            let does = one_line(&tool.description);
            format!("  {}({takes}){asks}: {does}", tool.name)
        }));
        servers.push(json!({
            "server": name,
            "started": why.is_none(),
            "error": why,
            "tools": own.iter().map(|tool| json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.input_schema,
                "needs_approval": tool.needs_approval,
            })).collect::<Vec<_>>(),
        }));
    }
    lines.extend(
        diagnostics
            .iter()
            .map(|problem| format!("agent.json: {}", one_line(problem))),
    );
    let desk = no_desk(daemon).filter(|_| !names.iter().any(|name| name == "desk"));
    lines.extend(
        desk.iter()
            .map(|(why, fix)| format!("No desk server: {why}. To fix it, {fix}.")),
    );
    let summary = if names.is_empty() {
        format!("{agent} has no MCP servers")
    } else {
        format!(
            "{agent} has {} with {}",
            count(names.len(), "MCP server", "MCP servers"),
            count(listed.len(), "tool", "tools")
        )
    };
    if names.is_empty() {
        lines.insert(0, format!("{summary}."));
    }
    let mut out = OutcomeBuilder::done(LIST, &summary);
    out.target = Some(agent_ref(agent));
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "started each server and asked it for its tools".into(),
    };
    out.data = Some(json!({
        "servers": servers,
        "problems": diagnostics,
        "desk": desk.map(|(why, _)| why),
    }));
    finish(out, &lines.join("\n"), &daemon.redactor())
}

pub(crate) fn updates(p: &Parsed, daemon: &Daemon, agent: &str) -> ExecResult {
    let root = daemon.bundle().root();
    let server = arg(p, "server").unwrap_or_default();
    let mode = flag(p, "mode").unwrap_or_default();
    let version = match ouro_daemon::hands::mcp_client::set_updates(root, server, mode == "auto") {
        Ok(version) => version,
        Err(why) => {
            return finish(
                failure(
                    UPDATES,
                    "mcp_updates_failed",
                    why,
                    format!(
                        "check `mcpServers` in agent.json and choose the exact Friends launch from `ouro-v2 mcp list {}`",
                        crate::shortest_name(root)
                    ),
                ),
                "",
                &daemon.redactor(),
            );
        }
    };
    let summary = if mode == "pinned" {
        format!("`{server}` pinned at {version}")
    } else if !daemon.bundle().agent.auto_update {
        format!(
            "Automatic updates selected for `{server}` at {version}, paused by the agent's `autoUpdate` setting"
        )
    } else {
        format!(
            "Automatic updates on for `{server}` at {version}; the daemon checks hourly and switches between two calls to it"
        )
    };
    let mut out = OutcomeBuilder::done(UPDATES, &summary);
    out.target = Some(agent_ref(agent));
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "read the server's update setting back from agent.json".into(),
    };
    out.data = Some(json!({"server": server, "mode": mode, "configured": version}));
    let mut text = summary;
    if let Some(sync) = crate::sync::report(root, daemon.clock().now_ms()) {
        text.push_str(&format!("\nbundle sync: {}", crate::sync::says(&sync).1));
    }
    finish(out, &text, &daemon.redactor())
}

/// A name that isn't among `valid`.
fn unknown(
    action: &str,
    code: &str,
    (kind, asked): (&str, &str),
    problem: String,
    valid: &[&str],
    list: &str,
) -> OutcomeBuilder {
    let fix = match did_you_mean(asked, valid) {
        Some(close) => format!("use `{close}`, the closest, or run `{list}` to see them all"),
        None if valid.is_empty() => format!("run `{list}` to see what the agent has"),
        None => format!("use one of {}; `{list}` says more", valid.join(", ")),
    };
    OutcomeBuilder::failed(
        action,
        AxErrorShape {
            code: code.into(),
            exit: EXIT_ERROR,
            thing: format!("{kind} {asked}"),
            problem,
            fix: Some(fix),
            actor: Some("agent-runnable".into()),
            valid: Some(valid.iter().map(|name| (*name).to_string()).collect()),
            detail: None,
        },
    )
}

/// `--args` as the object the tool gets, or what is wrong with it.
fn call_input(p: &Parsed) -> Result<Value, String> {
    let Some(raw) = flag(p, "args") else {
        return Ok(json!({}));
    };
    match serde_json::from_str::<Value>(raw) {
        Ok(input) if input.is_object() => Ok(input),
        Ok(_) => Err("--args is JSON, but not an object".into()),
        Err(e) => Err(format!("--args is not valid JSON: {e}")),
    }
}

/// Whether Desk answered that it is still starting: the call did not run (`admitting`), or its
/// status lacks what it is still reading (`detail_pending`). Each command starts a Desk of its own,
/// so "ask again" would get the same answer every time.
fn desk_is_starting(server: &str, answer: &str) -> bool {
    (server == "desk" || server.starts_with("desk-"))
        && serde_json::from_str::<Value>(answer)
            .is_ok_and(|said| said["state"] == "admitting" || said["detail_pending"] == true)
}

/// Runs `tool`, the server's own name for what the hooks know as `request.name`, between the
/// agent's tool hooks, as a turn would: they can block it, change what it is asked and change what
/// it answers. `Err` is why it did not run or what went wrong.
fn run_hooked(
    hooks: &Hooks,
    trust: Trust,
    mut request: ToolCall,
    tool: &str,
    redact: impl Fn(&str) -> String,
    execute: impl Fn(&ToolCall) -> ToolOutcome,
) -> Result<String, String> {
    let name = request.name.clone();
    let run = |event, input: &Value| {
        hooks.run_in_session(CLI_SESSION, trust, event, &name, input, &CancelToken::new())
    };
    let before = run(HookEvent::PreToolUse, &request.input);
    if let Some(reason) = before.blocked {
        return Err(format!("`{tool}` did not run, blocked by hook: {reason}"));
    }
    let mut context = before.injected_context;
    if let Some(changed) = before.args {
        request.input = changed;
    }
    let outcome = execute(&request);
    let mut content = redact(&outcome.content);
    let said = json!({"args": request.input, "content": content, "is_error": outcome.is_error});
    let after = run(HookEvent::PostToolUse, &said);
    if let Some(reason) = after.blocked {
        return Err(format!(
            "`{tool}` ran, and a hook held back its answer: {reason}"
        ));
    }
    content = after.content.map_or(content, |changed| redact(&changed));
    context.extend(after.injected_context);
    if outcome.is_error {
        content = content.replace(&name, tool);
    }
    let content = with_hook_context(content, &context);
    if outcome.is_error {
        Err(content)
    } else {
        Ok(content)
    }
}

/// Whose trust a call has: that of the turn whose shell it is typed in (`turn`), else Family's,
/// since a person at a terminal is asking. `Err` says why the turn may not use the agent's servers.
fn caller_trust(turn: Option<&str>, now_ms: u64) -> Result<Trust, (String, String)> {
    let (trust, stale) = match turn.map(|turn| Trust::of_shell(turn, now_ms)) {
        None => (Trust::Family, false),
        Some(Ok(trust)) => (trust, false),
        Some(Err(trust)) => (trust, true),
    };
    if !trust.is_guest() {
        return Ok(trust);
    }
    let env = Trust::SHELL_ENV;
    Err(if stale {
        (
            format!(
                "nothing ran, because the details of whose turn this shell belongs to ({env}) are broken or out of date, so the call counts as a friend's, and a friend's turn can't use the agent's MCP servers"
            ),
            "run it in a new shell call, which has its turn's own trust. A person whose terminal an agent opened can quit it, open it again themselves and run this there".into(),
        )
    } else {
        (
            format!(
                "nothing ran, because a call from a turn's shell has that turn's trust, here {}, and the agent's MCP servers need Own or Family trust: they can show other people's messages or private notes",
                trust.as_str()
            ),
            "answer from this chat and its files, or have the owner ask in their own chat".into(),
        )
    })
}

/// One tool to run for the command `action`, and who else its answer or work can reach.
pub(crate) struct Ask<'a> {
    pub action: &'a str,
    pub effect: AxEffect,
    pub server: &'a str,
    pub tool: &'a str,
    pub input: Value,
}

pub(crate) fn call(p: &Parsed, daemon: &Daemon) -> ExecResult {
    let input = match call_input(p) {
        Ok(input) => input,
        Err(problem) => {
            return finish(
                OutcomeBuilder::failed(
                    CALL,
                    AxErrorShape {
                        code: "mcp_arguments_invalid".into(),
                        exit: EXIT_USAGE,
                        thing: CALL.into(),
                        problem,
                        fix: Some(
                            r#"pass one JSON object, such as --args '{"query":"coffee"}'"#.into(),
                        ),
                        actor: Some("agent-runnable".into()),
                        valid: None,
                        detail: None,
                    },
                ),
                "",
                &daemon.redactor(),
            );
        }
    };
    let ask = Ask {
        action: CALL,
        // What a tool reaches is its own business; it may well be other people.
        effect: AxEffect::Others,
        server: arg(p, "server").unwrap_or_default(),
        tool: arg(p, "tool").unwrap_or_default(),
        input,
    };
    run(ask, daemon)
}

/// Runs one tool with the trust [`caller_trust`] gives. A tool that needs the person's approval is
/// refused: only a conversation can ask for it.
pub(crate) fn run(ask: Ask<'_>, daemon: &Daemon) -> ExecResult {
    let Ask {
        action,
        effect,
        server,
        tool,
        input,
    } = ask;
    let redactor = daemon.redactor();
    let list = format!("ouro mcp list{}", on_agent(daemon));
    let no = |out: OutcomeBuilder| finish(out, "", &redactor);
    let turn = std::env::var_os(Trust::SHELL_ENV);
    let turn = turn.as_ref().map(|turn| turn.to_string_lossy());
    let trust = match caller_trust(turn.as_deref(), daemon.clock().now_ms()) {
        Ok(trust) => trust,
        Err((problem, fix)) => return no(failure(action, "trust_needed", problem, fix)),
    };

    let (entries, diagnostics) = daemon.mcp_entries();
    let names: Vec<String> = entries.iter().map(|entry| entry.name.clone()).collect();
    let Some(entry) = entries.into_iter().find(|entry| entry.name == server) else {
        if let Some((why, fix)) = no_desk(daemon).filter(|_| server == "desk") {
            return no(failure(action, "mcp_server_failed", why, fix));
        }
        let named = format!("`{server}`");
        let problem = diagnostics
            .iter()
            .find(|problem| problem.contains(&named))
            .cloned()
            .unwrap_or_else(|| format!("the agent has no MCP server called {named}"));
        let valid: Vec<&str> = names.iter().map(String::as_str).collect();
        return no(unknown(
            action,
            "mcp_server_unknown",
            ("server", server),
            problem,
            &valid,
            &list,
        ));
    };
    let tools = daemon.own_mcp_client(vec![entry], Vec::new());
    let listed = tools.listed_tools();
    if let Some((_, why)) = down(&tools).into_iter().next() {
        let fix = format!("clear what it names, then run `{list}` to see it start");
        let problem = format!("the `{server}` MCP server did not start: {why}");
        return no(failure(action, "mcp_server_failed", problem, fix));
    }
    let Some(found) = listed.iter().find(|offered| offered.name == tool) else {
        let valid: Vec<&str> = listed.iter().map(|offered| offered.name.as_str()).collect();
        let problem = format!("the `{server}` MCP server has no tool called `{tool}`");
        return no(unknown(
            action,
            "mcp_tool_unknown",
            ("tool", tool),
            problem,
            &valid,
            &list,
        ));
    };
    let twin = |other: &&ListedTool| other.exposed == found.exposed && other.name != found.name;
    if let Some(twin) = listed.iter().find(twin) {
        let problem = format!(
            "the agent has one name for both `{tool}` and `{}` on `{server}`, so either might run, and nothing ran",
            twin.name
        );
        let fix = format!("have the `{server}` server rename one of them, then retry");
        return no(failure(action, "mcp_call_failed", problem, fix));
    }
    let hooks = match daemon.hooks() {
        Ok(hooks) => hooks,
        Err(why) => {
            let fix = "repair the hooks file, then retry".to_string();
            let problem = format!("the agent's hooks can't be read, so nothing ran: {why}");
            return no(failure(action, "mcp_call_failed", problem, fix));
        }
    };
    if found.needs_approval {
        let problem = format!(
            "`{tool}` can't be undone and agent.json asks for approval on `{server}`, so nothing ran"
        );
        let fix = format!(
            "ask the agent for it with `ouro chat {}`, where the person can approve it",
            agent_name(daemon)
        );
        return no(failure(action, "approval_needed", problem, fix));
    }
    let request = ToolCall {
        id: CLI_SESSION.into(),
        name: found.exposed.clone(),
        input,
    };
    let context = ToolContext {
        bundle_id: daemon.bundle().agent.name.clone(),
        session_id: caller(std::env::var("OURO_SESSION_ID").ok()),
        trust,
        approved: false,
        subagent_depth: 0,
        action_key: None,
        room_bytes: None,
    };
    let execute = |request: &ToolCall| {
        let asked = Instant::now();
        let mut outcome = tools.execute(request, &context);
        while desk_is_starting(server, &outcome.content) && asked.elapsed() < DESK_STARTS_WITHIN {
            std::thread::sleep(ASK_DESK_AGAIN);
            outcome = tools.execute(request, &context);
        }
        outcome
    };
    let redact = |text: &str| redactor.redact(text);
    let answer = match run_hooked(&hooks, context.trust, request, tool, redact, execute) {
        Ok(answer) => answer,
        Err(problem) => {
            let fix = format!(
                "do what it says, then retry; `{list}` shows the arguments each tool takes"
            );
            return no(failure(action, "mcp_call_failed", problem, fix));
        }
    };
    let mut out = OutcomeBuilder::done(action, format!("ran `{tool}` on `{server}`"));
    out.effect = effect;
    out.target = Some(AxRef {
        kind: "mcp-tool".into(),
        id: format!("{server}/{tool}"),
        name: None,
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "the server answered the call without an error".into(),
    };
    out.data = Some(json!({"server": server, "tool": tool, "result": answer}));
    finish(out, &answer, &redactor)
}
