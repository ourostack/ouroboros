//! An approved call to a tool server that is still starting waits for that start, so the answer
//! isn't spent on a tool nobody lists yet.

use super::mcp_client::{McpClientTools, names_server};
use ouro_core::{CancelToken, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long between looks at a starting server.
const LOOK_AGAIN: Duration = Duration::from_millis(50);

/// `tools`, once the server `call` goes to has finished starting, within the time a start may take
/// or until `stopped`. When the server didn't come up, that one call says why.
pub(crate) fn once_started(
    servers: &McpClientTools,
    tools: Arc<dyn ToolExecutor>,
    call: &ToolCall,
    stopped: &dyn Fn() -> bool,
) -> Arc<dyn ToolExecutor> {
    let Some(why) = why_not_started(servers, &call.name, stopped) else {
        return tools;
    };
    Arc::new(NotStarted {
        tools,
        call_id: call.id.clone(),
        tool: call.name.clone(),
        why: format!("`{}` did not run: {why}", call.name),
    })
}

fn why_not_started(
    servers: &McpClientTools,
    tool: &str,
    stopped: &dyn Fn() -> bool,
) -> Option<String> {
    let mine = || -> Vec<serde_json::Value> {
        let snapshot = servers.status_snapshot();
        let all = snapshot["servers"].as_array().into_iter().flatten();
        all.filter(|s| names_server(tool, s["name"].as_str().unwrap_or_default()))
            .cloned()
            .collect()
    };
    if mine().is_empty() {
        return None;
    }
    // Starts what nobody has started. A start another turn began is waited for below.
    servers.ensure_connected();
    let deadline = Instant::now() + servers.start_limit();
    loop {
        // Read before the tools: a start that ends in between is then in the list.
        let found = mine();
        if stopped() || servers.descriptors().iter().any(|d| d.name == tool) {
            return None;
        }
        if found.iter().any(|s| s["status"] == "starting") && Instant::now() < deadline {
            std::thread::sleep(LOOK_AGAIN);
            continue;
        }
        let down = found.iter().find(|s| s["connected"] != true)?;
        let name = down["name"].as_str().unwrap_or_default();
        let error = down["error"].as_str().unwrap_or("it is still starting");
        return Some(format!("the `{name}` MCP server did not start: {error}"));
    }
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
