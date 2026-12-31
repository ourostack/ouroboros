//! Which calls still start once a daemon has let its turns go ([`crate::Daemon::let_turns_go`]).

use ouro_core::{CancelToken, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome};
use std::sync::Arc;

/// What a turn has left when it says something or ends: it takes a moment, and somebody waits.
const LAST: [&str; 2] = ["send_message", "rest"];

/// A turn's tools. Once `leaving` is cancelled they start none but the [`LAST`]: another would
/// likely be cut off a moment later, and nobody could say what it had done.
pub(crate) struct LastCalls {
    pub(crate) tools: Arc<dyn ToolExecutor>,
    pub(crate) leaving: CancelToken,
}

impl ToolExecutor for LastCalls {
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
        if self.leaving.is_cancelled() && !LAST.contains(&call.name.as_str()) {
            return ToolOutcome::error(format!(
                "`{}` did not run: the daemon is about to restart, which would have cut it off. Call it again when you go on.",
                call.name
            ));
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

    struct Ran;

    impl ToolExecutor for Ran {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            Vec::new()
        }

        fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
            ToolOutcome::ok("ran")
        }
    }

    #[test]
    fn once_turns_are_let_go_only_a_word_or_a_rest_still_goes_out() {
        let leaving = CancelToken::new();
        let tools = LastCalls {
            tools: Arc::new(Ran),
            leaving: leaving.clone(),
        };
        let ctx = ToolContext {
            bundle_id: "mock".into(),
            session_id: "s".into(),
            trust: ouro_core::Trust::Own,
            approved: false,
            subagent_depth: 0,
            action_key: None,
        };
        let refused = |name: &str| {
            let call = ToolCall {
                id: "c".into(),
                name: name.into(),
                input: json!({}),
            };
            tools.execute(&call, &ctx).is_error
        };
        assert!(!refused("shell") && !refused("send_message"));
        leaving.cancel();
        assert!(refused("shell") && refused("read_file"));
        assert!(!refused("send_message") && !refused("rest"));
    }
}
