//! An approved call to a tool server that is still starting waits for that start, so the answer
//! isn't spent on a tool nobody lists yet.

use super::mcp_client::{McpClientTools, names_server};
use ouro_core::{
    CancelToken, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long between looks at a starting server.
const LOOK_AGAIN: Duration = Duration::from_millis(50);

/// `tools`, once the server `call` goes to has finished starting, within the time a start may take
/// or until the turn is cancelled. When the server didn't come up, that one call says why. `None`
/// when the daemon stops first: the answer is still good for the next one.
pub(crate) fn once_started(
    servers: &McpClientTools,
    tools: Arc<dyn ToolExecutor>,
    call: &ToolCall,
    cancel: &CancelToken,
    stopping: &CancelToken,
) -> Option<Arc<dyn ToolExecutor>> {
    let mine = || -> Vec<serde_json::Value> {
        let snapshot = servers.status_snapshot();
        let all = snapshot["servers"].as_array().into_iter().flatten();
        all.filter(|s| names_server(&call.name, s["name"].as_str().unwrap_or_default()))
            .cloned()
            .collect()
    };
    if mine().is_empty() || cancel.is_cancelled() {
        return Some(tools);
    }
    // Starts what nobody has started. A start another turn began is waited for below.
    servers.ensure_connected();
    let deadline = Instant::now() + servers.start_limit();
    let down = loop {
        // Read before the tools: a start that ends in between is then in the list.
        let found = mine();
        if servers.descriptors().iter().any(|d| d.name == call.name) || cancel.is_cancelled() {
            return Some(tools);
        }
        if stopping.is_cancelled() {
            return None;
        }
        if found.iter().any(|s| s["status"] == "starting") && Instant::now() < deadline {
            std::thread::sleep(LOOK_AGAIN);
            continue;
        }
        break found.into_iter().find(|s| s["connected"] != true);
    };
    let Some(down) = down else {
        return Some(tools);
    };
    let name = down["name"].as_str().unwrap_or_default();
    let error = down["error"].as_str().unwrap_or("it is still starting");
    Some(Arc::new(NotStarted {
        tools,
        call_id: call.id.clone(),
        tool: call.name.clone(),
        why: format!(
            "`{}` did not run: the `{name}` MCP server did not start: {error}",
            call.name
        ),
    }))
}

/// `tools`, with one call refused because its server didn't start. Asked again, the tool may run.
struct NotStarted {
    tools: Arc<dyn ToolExecutor>,
    call_id: String,
    tool: String,
    why: String,
}

impl ToolExecutor for NotStarted {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.tools.descriptors()
    }

    fn describe_offered(&self, tools: &mut [ToolDescriptor], trust: Trust) {
        self.tools.describe_offered(tools, trust);
    }

    fn why_missing(&self, tool: &str) -> Option<String> {
        self.tools.why_missing(tool)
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
            return ToolOutcome::error(self.why.clone());
        }
        self.tools.execute_cancellable(call, ctx, cancel)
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
            room_bytes: None,
        };
        let going = CancelToken::new();
        let version = daemon.versions.latest();
        let catalog = version.discovery(Arc::new(ouro_hands::CompositeTools::new(vec![
            servers.clone(),
            version.skill_tools(),
        ])));
        let tools = once_started(servers, catalog, &call("approved"), &going, &going).unwrap();

        let refused = tools.execute(&call("approved"), &ctx);
        let error = servers.status_snapshot()["servers"][0]["error"].clone();
        assert!(refused.is_error);
        assert_eq!(
            refused.content,
            format!(
                "`mcp__gone__poke` did not run: the `gone` MCP server did not start: {}",
                error.as_str().unwrap()
            )
        );
        let later = tools.execute(&call("later"), &ctx);
        assert!(!later.content.contains("did not start"), "{later:?}");
        let offered = ouro_core::offered_tools(tools.as_ref(), ctx.trust);
        let tool = |name: &str| offered.iter().find(|t| t.name == name).unwrap();
        assert!(tool("list_skills").defer_loading);
        assert!(tool("find_tools").description.contains("list_skills"));
        assert!(
            tools
                .why_missing("mcp__gone__poke")
                .unwrap()
                .contains("mcpServers.gone")
        );
    }
}
