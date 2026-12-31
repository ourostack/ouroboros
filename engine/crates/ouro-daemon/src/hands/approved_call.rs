//! An approved call to a tool server that is still starting waits for that start, so the answer
//! isn't spent on a tool nobody lists yet.

use super::mcp_client::{McpClientTools, names_server};
use ouro_core::exec::Alive;
use ouro_core::{
    CancelToken, Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long between looks at a starting server.
const LOOK_AGAIN: Duration = Duration::from_millis(50);

/// What came of waiting for the server an approved call goes to.
pub(crate) enum Waited {
    /// It is up, the call goes to no server, or the turn was cancelled.
    GoOn,
    /// It didn't come up, and why.
    NotStarted(String),
    /// The daemon stops first: the answer is still good for the next one.
    Stopping,
}

/// Waits until the server `call` goes to has finished starting, within the time a start may take
/// or until the turn is cancelled. Someone who writes meanwhile is answered by this same turn, so
/// their words end the wait once it has lasted as long as any turn waits for a server.
pub(crate) fn wait_for_server(
    servers: &McpClientTools,
    call: &ToolCall,
    cancel: &CancelToken,
    stopping: &CancelToken,
) -> Waited {
    let mine = || -> Vec<serde_json::Value> {
        let snapshot = servers.status_snapshot();
        let all = snapshot["servers"].as_array().into_iter().flatten();
        all.filter(|s| names_server(&call.name, s["name"].as_str().unwrap_or_default()))
            .cloned()
            .collect()
    };
    if mine().is_empty() || cancel.is_cancelled() {
        return Waited::GoOn;
    }
    let limit = servers.start_limit();
    let began = Instant::now();
    let deadline = began + limit;
    // Twice the limit, because the first look below may itself wait for a start.
    let _alive = cancel.within(limit * 2, Alive::WaitingFor("an MCP server to start"));
    // Starts what nobody has started. A start still going on is waited for below.
    servers.ensure_connected();
    // Why the server stayed down when it was started again.
    let mut revived = None;
    let down = loop {
        // Read before the tools: a start that ends in between is then in the list.
        let found = mine();
        // A server that is down keeps its tools listed, so being listed isn't being up.
        let listed = servers.descriptors().iter().any(|d| d.name == call.name);
        let up = found.iter().any(|s| s["connected"] == true);
        if listed && up || cancel.is_cancelled() {
            return Waited::GoOn;
        }
        if stopping.is_cancelled() {
            return Waited::Stopping;
        }
        if let Some(starting) = found.iter().find(|s| s["status"] == "starting")
            && Instant::now() < deadline
        {
            if cancel.has_steering() && began.elapsed() >= servers.turn_wait() {
                return Waited::NotStarted(format!(
                    "`{}` did not run: the `{}` MCP server is still starting, and a new message came meanwhile. Answer it, and call the tool again if it is still wanted",
                    call.name,
                    starting["name"].as_str().unwrap_or_default(),
                ));
            }
            if revived.is_some() {
                revived = Some(None);
            }
            std::thread::sleep(LOOK_AGAIN);
            continue;
        }
        if listed && revived.is_none() {
            revived = Some(servers.revive(&call.name));
            continue;
        }
        break found.into_iter().find(|s| s["connected"] != true);
    };
    let Some(down) = down else {
        return Waited::GoOn;
    };
    let name = down["name"].as_str().unwrap_or_default();
    let revived = revived.flatten();
    let error = revived
        .as_deref()
        .or(down["error"].as_str())
        .unwrap_or("it is still starting");
    Waited::NotStarted(format!(
        "`{}` did not run: the `{name}` MCP server did not start: {error}",
        call.name
    ))
}

/// `tools`, with one call refused because its server didn't start. Asked again, the tool may run.
/// Until that refusal the tool is listed with the `binding` it was approved under, or the turn
/// would refuse the call before it gets here, without the reason.
pub(crate) fn refusing(
    tools: Arc<dyn ToolExecutor>,
    call: &ToolCall,
    binding: Option<&String>,
    why: String,
) -> Arc<dyn ToolExecutor> {
    Arc::new(NotStarted {
        tools,
        call_id: call.id.clone(),
        tool: call.name.clone(),
        binding: binding.cloned(),
        why,
        refused: AtomicBool::new(false),
    })
}

struct NotStarted {
    tools: Arc<dyn ToolExecutor>,
    call_id: String,
    tool: String,
    binding: Option<String>,
    why: String,
    refused: AtomicBool,
}

impl ToolExecutor for NotStarted {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut all = self.tools.descriptors();
        if !self.refused.load(Ordering::SeqCst) {
            all.retain(|d| d.name != self.tool);
            all.push(ToolDescriptor {
                name: self.tool.clone(),
                description: String::new(),
                input_schema: serde_json::json!({"type": "object"}),
                binding: self.binding.clone(),
                effect: Effect::Write,
                confirm: true,
                defer_loading: false,
                takes_repeatable: false,
                refuses_guests: false,
                in_chat: false,
            });
        }
        all
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        if call.id == self.call_id && call.name == self.tool {
            self.refused.store(true, Ordering::SeqCst);
            return ToolOutcome::error(self.why.clone());
        }
        self.tools.execute_cancellable(call, ctx, cancel)
    }

    fn why_missing(&self, tool: &str) -> Option<String> {
        self.tools.why_missing(tool)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_approved_call_is_refused_and_it_says_why_its_server_is_down() {
        let dir = tempfile::tempdir().unwrap();
        let config = json!({
            "name": "mock",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "mcpServers": {"gone": {"command": dir.path().join("no-such-program")}}
        });
        std::fs::write(dir.path().join("agent.json"), config.to_string()).unwrap();
        let daemon = crate::Daemon::open(dir.path()).unwrap();
        let servers = daemon.mcp_tools();
        let call = |id: &str| ToolCall {
            id: id.into(),
            name: "mcp__gone__poke".into(),
            input: json!({}),
        };
        let ctx = ToolContext {
            bundle_id: "mock".into(),
            session_id: "s".into(),
            trust: ouro_core::Trust::Own,
            approved: true,
            subagent_depth: 0,
            action_key: None,
        };
        let going = CancelToken::new();
        let Waited::NotStarted(why) = wait_for_server(servers, &call("approved"), &going, &going)
        else {
            panic!("a program that doesn't exist started");
        };
        let tools = refusing(servers.clone(), &call("approved"), None, why);
        let listed = || {
            let all = tools.descriptors();
            all.iter().any(|d| d.name == "mcp__gone__poke")
        };
        assert!(listed(), "the approved call must get as far as its reason");

        let refused = tools.execute(&call("approved"), &ctx);
        let error = servers.status_snapshot()["servers"][0]["error"].clone();
        assert!(refused.is_error);
        assert!(!listed(), "the model is offered a tool nobody serves");
        assert_eq!(
            refused.content,
            format!(
                "`mcp__gone__poke` did not run: the `gone` MCP server did not start: {}",
                error.as_str().unwrap()
            )
        );
        let later = tools.execute(&call("later"), &ctx);
        assert!(!later.content.contains("did not start"), "{later:?}");
    }
}
