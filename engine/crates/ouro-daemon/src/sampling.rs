//! Lets a bundle MCP server think with the agent's own model. A server configured with
//! `"sampling": true` in `agent.json` may send `sampling/createMessage`; this answers it on the
//! inner lane, the agent's own thinking, so the server never owns a provider or a key. friends
//! uses it to turn what happened in a room into impressions: a quick pass asks for a cheap answer
//! (low `intelligencePriority`, answered at low effort) and dreaming asks for the lane's best.
//! Servers without the key are still refused, as before.

use crate::providers::LaneExecutorRegistry;
use ouro_core::{CancelToken, Effort, Message, ModelRequest, StopReason, SystemBlock};
use ouro_mcp::{ClientHandler, RpcError};
use ouro_mind::bundle::LaneName;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, PoisonError};

pub struct LaneSampler {
    lanes: Arc<Mutex<Option<LaneExecutorRegistry>>>,
    model: String,
    accounting: Option<Box<dyn Fn() -> Option<Arc<crate::TurnCalls>> + Send + Sync>>,
}

impl LaneSampler {
    /// `lanes` is the daemon's own registry, filled once a model is attached; `model` is the inner
    /// lane's model.
    pub fn new(lanes: Arc<Mutex<Option<LaneExecutorRegistry>>>, model: impl Into<String>) -> Self {
        Self {
            lanes,
            model: model.into(),
            accounting: None,
        }
    }

    pub(crate) fn with_accounting(
        mut self,
        start: impl Fn() -> Option<Arc<crate::TurnCalls>> + Send + Sync + 'static,
    ) -> Self {
        self.accounting = Some(Box::new(start));
        self
    }
}

/// The text of one MCP sampling message: `{type: "text", text}` or a list of such blocks.
fn text_of(content: &Value) -> String {
    match content {
        Value::Array(blocks) => blocks.iter().map(text_of).collect::<Vec<_>>().join("\n"),
        block => block
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    }
}

/// The model request a sampling call asks for, on the inner lane.
pub fn sampling_request(params: &Value, model: &str) -> Result<ModelRequest, RpcError> {
    let messages: Vec<Message> = params
        .get("messages")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .map(|m| {
                    let text = text_of(m.get("content").unwrap_or(&Value::Null));
                    if m.get("role").and_then(Value::as_str) == Some("assistant") {
                        Message::assistant_text(text)
                    } else {
                        Message::user_text(text)
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    if messages.is_empty() {
        return Err(RpcError::new(-32602, "sampling needs at least one message"));
    }
    let mut request = ModelRequest::new(LaneName::Inner.as_str(), model, messages);
    if let Some(system) = params
        .get("systemPrompt")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        request.system = vec![SystemBlock::plain(system)];
    }
    if let Some(max) = params.get("maxTokens").and_then(Value::as_u64) {
        // The provider lowers this to what the model can write.
        request.max_tokens = u32::try_from(max).unwrap_or(u32::MAX);
    }
    let intelligence = params
        .pointer("/modelPreferences/intelligencePriority")
        .and_then(Value::as_f64);
    if intelligence.is_some_and(|i| i < 0.5) {
        request.effort = Some(Effort::Low);
    }
    Ok(request)
}

impl ClientHandler for LaneSampler {
    fn supports_sampling(&self) -> bool {
        true
    }

    fn create_message(&self, params: &Value) -> Result<Value, RpcError> {
        let request = sampling_request(params, &self.model)?;
        let executor = self
            .lanes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|lanes| lanes.executor(LaneName::Inner))
            .ok_or_else(|| {
                RpcError::new(-1, "the agent's model is not ready yet; ask again shortly")
            })?;
        let calls = self.accounting.as_ref().and_then(|start| start());
        let mut cancel = CancelToken::new();
        if let Some(log) = &calls {
            cancel = cancel.with_model_calls(log.clone());
        }
        let response = cancel
            .call_model(executor.as_ref(), &request, None)
            .and_then(ouro_core::collect_response)
            .map_err(|e| RpcError::new(-1, format!("the agent's inner lane failed: {e}")))?;
        if let Some(log) = calls {
            log.replied(&response.text());
        }
        let stop = match &response.stop {
            StopReason::EndTurn => "endTurn",
            StopReason::ToolUse => "toolUse",
            StopReason::MaxTokens => "maxTokens",
            StopReason::Other(reason) => reason,
        };
        Ok(json!({
            "role": "assistant",
            "content": {"type": "text", "text": response.text()},
            "model": self.model,
            "stopReason": stop,
        }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::synthetic::SyntheticModel;
    use ouro_core::{ModelError, ModelEvent, ModelExecutor, ModelStream};

    fn ask(intelligence: f64) -> Value {
        json!({
            "systemPrompt": "You read rooms.",
            "maxTokens": 1500,
            "modelPreferences": { "intelligencePriority": intelligence },
            "messages": [{ "role": "user", "content": { "type": "text", "text": "what happened?" } }],
        })
    }

    #[test]
    fn a_quick_pass_asks_the_inner_lane_at_low_effort() {
        let req = sampling_request(&ask(0.2), "inner-model").unwrap();
        assert_eq!(req.lane, "inner");
        assert_eq!(req.model, "inner-model");
        assert_eq!(req.max_tokens, 1500);
        assert_eq!(req.effort, Some(Effort::Low));
        assert_eq!(req.system, vec![SystemBlock::plain("You read rooms.")]);
        assert_eq!(req.messages, vec![Message::user_text("what happened?")]);
    }

    #[test]
    fn dreaming_keeps_the_lanes_effort_and_the_tokens_it_asked_for() {
        let mut params = ask(0.9);
        params["maxTokens"] = json!(32_000);
        params["messages"] = json!([
            { "role": "user", "content": [{ "type": "text", "text": "a" }, { "type": "text", "text": "b" }] },
            { "role": "assistant", "content": { "type": "text", "text": "c" } },
        ]);
        let req = sampling_request(&params, "m").unwrap();
        assert_eq!(req.effort, None);
        assert_eq!(req.max_tokens, 32_000);
        assert_eq!(
            req.messages,
            vec![Message::user_text("a\nb"), Message::assistant_text("c")]
        );
    }

    #[test]
    fn a_request_without_messages_is_refused() {
        assert!(sampling_request(&json!({ "messages": [] }), "m").is_err());
        assert!(sampling_request(&json!({}), "m").is_err());
    }

    #[test]
    fn the_answer_comes_from_the_inner_lane_once_the_model_is_attached() {
        let lanes = Arc::new(Mutex::new(None));
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ouro_arc::ArcStore::open_bundle(dir.path()).unwrap());
        let saved = store.clone();
        let sampler =
            LaneSampler::new(Arc::clone(&lanes), "inner-model").with_accounting(move || {
                Some(Arc::new(crate::TurnCalls {
                    store: saved.clone(),
                    clock: Arc::new(ouro_core::SystemClock),
                    redactor: Arc::new(ouro_core::redact::SecretRedactor::new()),
                    sink: Arc::new(ouro_core::telemetry::NullSink),
                    session: "mcp:sampling".into(),
                    turn: "sample-1".into(),
                    requested_model: "inner-model".into(),
                    account: None,
                    scheduled: Vec::new(),
                    inline: Mutex::default(),
                }))
            });
        assert!(sampler.supports_sampling());
        assert!(
            sampler.create_message(&ask(0.2)).is_err(),
            "no model attached yet"
        );

        struct Refuses;
        impl ModelExecutor for Refuses {
            fn complete(
                &self,
                _: &ModelRequest,
                _: &CancelToken,
            ) -> Result<ModelStream, ModelError> {
                panic!("sampling must not use the outward lane")
            }
        }
        *lanes.lock().unwrap() =
            Some(LaneExecutorRegistry::new(Arc::new(Refuses)).with_inner(Arc::new(SyntheticModel)));
        let reply = sampler.create_message(&ask(0.2)).unwrap();
        let rows = store
            .query_readonly(
                "SELECT turn_id, output_tokens FROM model_calls",
                Default::default(),
            )
            .unwrap()
            .rows;
        assert_eq!(rows, [json!({"turn_id":"sample-1","output_tokens":1})]);
        assert_eq!(reply["role"], "assistant");
        assert_eq!(reply["model"], "inner-model");
        assert_eq!(reply["stopReason"], "endTurn");
        assert_eq!(reply["content"]["type"], "text");
        assert!(
            reply["content"]["text"]
                .as_str()
                .unwrap()
                .contains("what happened?")
        );
    }

    #[test]
    fn an_answer_that_ran_out_of_room_says_so() {
        struct CutOff;
        impl ModelExecutor for CutOff {
            fn complete(
                &self,
                _: &ModelRequest,
                _: &CancelToken,
            ) -> Result<ModelStream, ModelError> {
                Ok(Box::new(
                    [
                        Ok(ModelEvent::TextDelta("[{\"op\":\"ad".into())),
                        Ok(ModelEvent::Stop(StopReason::MaxTokens)),
                    ]
                    .into_iter(),
                ))
            }
        }
        let lanes = LaneExecutorRegistry::new(Arc::new(CutOff));
        let reply = LaneSampler::new(Arc::new(Mutex::new(Some(lanes))), "m")
            .create_message(&ask(0.2))
            .unwrap();
        assert_eq!(reply["stopReason"], "maxTokens");
        assert_eq!(reply["content"]["text"], "[{\"op\":\"ad");
    }
}
