//! Composition of the built-in tools. The sub-agent spawner is built by the caller (daemon or
//! CLI) from the *base* tool set returned by [`base_tools`], then wrapped back around it with
//! [`with_subagents`]. That keeps this crate acyclic: it never owns an agent loop, it only
//! implements `ouro_core::SubagentSpawner`'s tool surface.

use crate::fs::FsTools;
use crate::shell::ShellTools;
use ouro_core::subagent::SubagentTools;
use ouro_core::{
    CancelToken, SubagentSpawner, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
};
use std::sync::Arc;

mod discovery;
pub use discovery::Hidden;

/// Routes each call to the first member that declares the tool.
pub struct CompositeTools {
    members: Vec<Arc<dyn ToolExecutor>>,
}

impl CompositeTools {
    pub fn new(members: Vec<Arc<dyn ToolExecutor>>) -> Self {
        Self { members }
    }
}

impl ToolExecutor for CompositeTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut seen = std::collections::BTreeSet::new();
        self.members
            .iter()
            .flat_map(|m| m.descriptors())
            .filter(|d| seen.insert(d.name.clone()))
            .collect()
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }

    /// Passes the turn's token to the member, so cancelling the turn reaches its tools.
    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        for member in &self.members {
            if member.descriptors().iter().any(|d| d.name == call.name) {
                return member.execute_cancellable(call, ctx, cancel);
            }
        }
        ToolOutcome::error(format!("unknown tool `{}`", call.name))
    }

    fn why_missing(&self, tool: &str) -> Option<String> {
        self.members.iter().find_map(|m| m.why_missing(tool))
    }
}

/// Filesystem and shell tools for one workspace.
pub fn base_tools(fs: FsTools, shell: ShellTools) -> Arc<dyn ToolExecutor> {
    Arc::new(CompositeTools::new(vec![Arc::new(fs), Arc::new(shell)]))
}

/// Adds `subagent_spawn`, `subagent_wait` and `subagent_cancel` in front of
/// `base`.
pub fn with_subagents(
    base: Arc<dyn ToolExecutor>,
    spawner: Arc<dyn SubagentSpawner>,
) -> Arc<dyn ToolExecutor> {
    Arc::new(SubagentTools::new(base, spawner))
}
