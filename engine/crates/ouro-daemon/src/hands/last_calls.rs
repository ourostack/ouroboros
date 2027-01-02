//! Which calls still start once a daemon has let its turns go ([`crate::Daemon::let_turns_go`]),
//! and which one a turn has only for what it was handed.

use ouro_core::{
    CancelToken, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// What a turn has left when it says something or ends: it takes a moment, and somebody waits.
const LAST: [&str; 2] = ["send_message", "rest"];

/// A turn's tools. Once `leaving` is cancelled they start none but the [`LAST`]: another would
/// likely be cut off a moment later, and nobody could say what it had done. After one that didn't
/// start, not even those: "it's done" was written before the agent knew.
pub(crate) struct LastCalls {
    tools: Arc<dyn ToolExecutor>,
    leaving: CancelToken,
    refused: AtomicBool,
    /// Whether another session put a file in this turn's chat. Only then may a turn below
    /// [`Trust::Friend`] call `send_message`, which checks that it sends nothing else.
    handed_files: Box<dyn Fn() -> bool + Send + Sync>,
}

impl LastCalls {
    pub(crate) fn new(
        tools: Arc<dyn ToolExecutor>,
        leaving: CancelToken,
        handed_files: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            tools,
            leaving,
            refused: AtomicBool::new(false),
            handed_files: Box::new(handed_files),
        }
    }
}

impl ToolExecutor for LastCalls {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut tools = self.tools.descriptors();
        if let Some(send) = tools.iter_mut().find(|t| t.name == "send_message") {
            send.checks_trust = (self.handed_files)();
        }
        tools
    }

    fn describe_offered(&self, tools: &mut [ToolDescriptor], trust: Trust) {
        self.tools.describe_offered(tools, trust);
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
        if self.leaving.is_cancelled()
            && (!LAST.contains(&call.name.as_str()) || self.refused.load(Ordering::SeqCst))
        {
            self.refused.store(true, Ordering::SeqCst);
            return ToolOutcome::not_run(format!(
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
        let tools = LastCalls::new(Arc::new(Ran), leaving.clone(), || false);
        let ctx = ToolContext {
            bundle_id: "mock".into(),
            session_id: "s".into(),
            trust: ouro_core::Trust::Own,
            approved: false,
            subagent_depth: 0,
            action_key: None,
            room_bytes: None,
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
        assert!(!refused("send_message") && !refused("rest"));
        assert!(refused("shell") && refused("read_file"));
        assert!(refused("send_message"), "it may say that the command ran");
    }
}
