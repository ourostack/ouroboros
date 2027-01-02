//! Lets a bundle MCP server think with the agent's own model. A server configured with
//! `"sampling": true` in `agent.json` may send `sampling/createMessage`; this answers it on the
//! inner lane, the agent's own thinking, so the server never owns a provider or a key. friends
//! uses it to turn what happened in a room into impressions: a quick pass asks for a cheap answer
//! (low `intelligencePriority`, answered at low effort) and dreaming asks for the lane's best.
//! Servers without the key are still refused, as before.

use crate::providers::LaneExecutorRegistry;
use ouro_core::exec::ModelCallLog;
use ouro_core::telemetry::{NullSink, TelemetryEvent, TelemetrySink};
use ouro_core::{
    CancelToken, Clock, Effort, Message, ModelExecutor, ModelRequest, ModelResponse, StopReason,
    SystemBlock, SystemClock, TriedModel,
};
use ouro_mcp::{ClientHandler, RpcError};
use ouro_mind::bundle::LaneName;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, PoisonError};

pub struct LaneSampler {
    lanes: Arc<Mutex<Option<LaneExecutorRegistry>>>,
    model: Box<dyn Fn() -> String + Send + Sync>,
    telemetry: Arc<dyn TelemetrySink>,
    never_stand_in: Box<dyn Fn() -> Vec<String> + Send + Sync>,
    ledger: Box<dyn Fn() -> Option<Arc<dyn ModelCallLog>> + Send + Sync>,
}

impl LaneSampler {
    /// `lanes` is the daemon's own registry, filled once a model is attached; `model` is the inner
    /// lane's model.
    pub fn new(lanes: Arc<Mutex<Option<LaneExecutorRegistry>>>, model: impl Into<String>) -> Self {
        let model = model.into();
        Self::following(lanes, move || model.clone())
    }

    /// Like [`Self::new`], asking `model` for the name each time, since the owner can change the
    /// lane's model while the daemon runs.
    pub fn following(
        lanes: Arc<Mutex<Option<LaneExecutorRegistry>>>,
        model: impl Fn() -> String + Send + Sync + 'static,
    ) -> Self {
        Self {
            lanes,
            model: Box::new(model),
            telemetry: Arc::new(NullSink),
            never_stand_in: Box::new(Vec::new),
            ledger: Box::new(|| None),
        }
    }

    /// Never asks the models that `never` gives at that moment in place of one that was blocked.
    #[must_use]
    pub fn never_asking(mut self, never: impl Fn() -> Vec<String> + Send + Sync + 'static) -> Self {
        self.never_stand_in = Box::new(never);
        self
    }

    /// Saves what its calls cost in the ledger that `ledger` gives once there is one.
    pub(crate) fn counting(
        mut self,
        ledger: impl Fn() -> Option<Arc<dyn ModelCallLog>> + Send + Sync + 'static,
    ) -> Self {
        self.ledger = Box::new(ledger);
        self
    }

    /// Tells `sink` of a request that a model's provider blocked.
    #[must_use]
    pub fn with_telemetry(mut self, sink: Arc<dyn TelemetrySink>) -> Self {
        self.telemetry = sink;
        self
    }

    pub fn model(&self) -> String {
        (self.model)()
    }

    /// What the inner lane runs on now, once the daemon has a model.
    pub fn executor(&self) -> Option<Arc<dyn ModelExecutor>> {
        self.lanes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|lanes| lanes.executor(LaneName::Inner))
    }

    /// The inner lane's answer to `request`.
    pub fn ask(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelResponse, String> {
        self.complete(&mut request.clone(), cancel)
    }

    fn complete(
        &self,
        request: &mut ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelResponse, String> {
        let executor = self
            .executor()
            .ok_or("the agent's model is not ready yet; ask again shortly")?;
        request.never_stand_in = (self.never_stand_in)();
        let cancel = &crate::nerves::costs::counted(cancel, (self.ledger)().as_ref());
        let ask = |request: &ModelRequest| {
            executor
                .complete(request, cancel)
                .and_then(ouro_core::collect_response)
        };
        // What an earlier request of this turn left there is not this one's.
        cancel.set_models_tried(Vec::new());
        let mut answer = ask(request);
        let mut tried = Vec::new();
        let mut blocked = String::new();
        let mut nobody_answered = false;
        let mut blocked_at = None;
        loop {
            let next = match (&answer, request.fallback.take()) {
                (Err(ouro_core::ModelError::RefusedForNow { category, fallback }), _) => {
                    blocked.clone_from(category);
                    blocked_at.get_or_insert_with(|| SystemClock.now_ms());
                    tried.clone_from(&fallback.tried);
                    Some(fallback.as_ref().clone())
                }
                (Err(e), Some(asked)) if e.passes_over_a_stand_in() => {
                    let (passed, next) = asked.passed_over();
                    tried = passed;
                    next
                }
                (_, asked) => {
                    request.fallback = asked;
                    break;
                }
            };
            let Some(next) = next else {
                nobody_answered = true;
                break;
            };
            request.fallback = Some(next);
            answer = ask(request);
        }
        if let Err(ouro_core::ModelError::Refused(category)) = &answer {
            let asked = cancel.models_tried();
            if asked.len() > tried.len() {
                tried = asked;
            } else {
                let model = (request.fallback.as_ref()).map_or(&request.model, |f| &f.to);
                tried.push(TriedModel {
                    model: model.clone(),
                    outcome: category.to_string(),
                    said: category.said().cloned(),
                });
            }
        }
        if nobody_answered {
            answer = Err(ouro_core::ModelError::Refused(
                ouro_core::Refusal::from(blocked).of_all(&tried),
            ));
        }
        if !tried.is_empty() {
            let by = request.fallback.as_ref().filter(|_| answer.is_ok());
            self.telemetry.emit(TelemetryEvent::model_blocked(
                "daemon",
                blocked_at.unwrap_or_else(|| SystemClock.now_ms()),
                LaneName::Inner.as_str(),
                &tried,
                by.map(|f| f.to.as_str()),
            ));
        }
        answer.map_err(|e| format!("the agent's inner lane failed: {e}"))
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
        request.max_tokens = Some(u32::try_from(max).unwrap_or(u32::MAX));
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
        let model = self.model();
        let mut request = sampling_request(params, &model)?;
        let response = self
            .complete(&mut request, &CancelToken::new())
            .map_err(|e| RpcError::new(-1, e))?;
        let stop = match &response.stop {
            StopReason::EndTurn => "endTurn",
            StopReason::ToolUse => "toolUse",
            StopReason::MaxTokens => "maxTokens",
            StopReason::WroteCall => "wroteCall",
            StopReason::Other(reason) => reason,
        };
        Ok(json!({
            "role": "assistant",
            "content": {"type": "text", "text": response.text()},
            "model": request.fallback.map_or(model, |f| f.to),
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
        assert_eq!(req.max_tokens, Some(1500));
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
        assert_eq!(req.max_tokens, Some(32_000));
        assert_eq!(
            req.messages,
            vec![Message::user_text("a\nb"), Message::assistant_text("c")]
        );
    }

    #[test]
    fn its_calls_are_counted() {
        use ouro_core::exec::ModelCall;
        #[derive(Default)]
        struct Log(Mutex<Vec<String>>);
        impl ModelCallLog for Log {
            fn now_ms(&self) -> u64 {
                1
            }
            fn record(&self, call: ModelCall, _: Option<u64>) {
                self.0.lock().unwrap().push(call.model);
            }
            fn acted(&self) {}
        }
        struct Dispatches;
        impl ModelExecutor for Dispatches {
            fn complete(
                &self,
                request: &ModelRequest,
                cancel: &CancelToken,
            ) -> Result<ModelStream, ModelError> {
                let call = cancel.dispatch_model(&request.model, None, None);
                Ok(call.stream(SyntheticModel.complete(request, cancel)?))
            }
        }
        let log = Arc::new(Log::default());
        let ledger: Arc<dyn ModelCallLog> = log.clone();
        let lanes = LaneExecutorRegistry::new(Arc::new(Dispatches));
        LaneSampler::new(Arc::new(Mutex::new(Some(lanes))), "inner-model")
            .counting(move || Some(Arc::clone(&ledger)))
            .create_message(&ask(0.2))
            .unwrap();
        assert_eq!(log.0.lock().unwrap()[0], "inner-model");
    }

    #[test]
    fn a_request_without_messages_is_refused() {
        assert!(sampling_request(&json!({ "messages": [] }), "m").is_err());
        assert!(sampling_request(&json!({}), "m").is_err());
    }

    #[test]
    fn the_answer_comes_from_the_inner_lane_once_the_model_is_attached() {
        let lanes = Arc::new(Mutex::new(None));
        let sampler = LaneSampler::new(Arc::clone(&lanes), "inner-model");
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

    struct TakesOver {
        streaming: bool,
        refuses_again: bool,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl ModelExecutor for TakesOver {
        fn complete(
            &self,
            request: &ModelRequest,
            _: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if request.fallback.is_none() || self.refuses_again {
                // A provider names each model once, so a refusal by the last one is final.
                let refusal = if request.fallback.is_some() {
                    ModelError::Refused("blocked".into())
                } else {
                    ModelError::RefusedForNow {
                        category: "blocked".into(),
                        fallback: Box::new(ouro_core::ModelFallback {
                            from: "inner-model".into(),
                            to: "older-model".into(),
                            ..Default::default()
                        }),
                    }
                };
                return if self.streaming {
                    Ok(Box::new(std::iter::once(Err(refusal))))
                } else {
                    Err(refusal)
                };
            }
            assert_eq!(request.fallback.as_ref().unwrap().to, "older-model");
            Ok(Box::new(
                [
                    Ok(ModelEvent::TextDelta("PICKS [1]".into())),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ]
                .into_iter(),
            ))
        }
    }

    #[test]
    fn sampling_and_memory_reads_keep_the_providers_takeover() {
        for streaming in [false, true] {
            let executor = Arc::new(TakesOver {
                streaming,
                refuses_again: false,
                calls: std::sync::atomic::AtomicUsize::new(0),
            });
            let lanes = LaneExecutorRegistry::new(executor.clone());
            let sampler = LaneSampler::new(Arc::new(Mutex::new(Some(lanes))), "inner-model");
            let reply = sampler.create_message(&ask(0.2)).unwrap();
            assert_eq!(reply["model"], "older-model");
            assert_eq!(reply["content"]["text"], "PICKS [1]");
            let request = sampling_request(&ask(0.2), "inner-model").unwrap();
            assert_eq!(
                sampler.ask(&request, &CancelToken::new()).unwrap().text(),
                "PICKS [1]"
            );
            assert!(request.fallback.is_none());
            assert_eq!(executor.calls.load(std::sync::atomic::Ordering::SeqCst), 4);
        }
    }

    #[test]
    fn a_second_refusal_is_returned_without_another_takeover() {
        let executor = Arc::new(TakesOver {
            streaming: false,
            refuses_again: true,
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let lanes = LaneExecutorRegistry::new(executor.clone());
        let sink = Arc::new(ouro_core::telemetry::MemorySink::default());
        let sampler = LaneSampler::new(Arc::new(Mutex::new(Some(lanes))), "inner-model")
            .with_telemetry(sink.clone());
        assert!(sampler.create_message(&ask(0.2)).is_err());
        assert_eq!(sink.names(), ["model_blocked"], "one for the whole request");
        assert_eq!(sink.events()[0].attrs["answered_by"], Value::Null);
        assert_eq!(executor.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn a_blocked_search_is_recorded_without_what_its_turn_was_told() {
        struct Refuses;
        impl ModelExecutor for Refuses {
            fn complete(
                &self,
                _: &ModelRequest,
                _: &CancelToken,
            ) -> Result<ModelStream, ModelError> {
                Err(ModelError::Refused("bio".into()))
            }
        }
        let lanes = LaneExecutorRegistry::new(Arc::new(Refuses));
        let sink = Arc::new(ouro_core::telemetry::MemorySink::default());
        let sampler = LaneSampler::new(Arc::new(Mutex::new(Some(lanes))), "inner-model")
            .with_telemetry(sink.clone());
        let token = CancelToken::new();
        token.set_models_tried(vec![TriedModel {
            model: "other-model".into(),
            outcome: "cyber".into(),
            said: None,
        }]);
        let request = sampling_request(&ask(0.2), "inner-model").unwrap();
        assert!(sampler.ask(&request, &token).is_err());
        assert_eq!(
            sink.events()[0].attrs["tried"],
            json!([{"model": "inner-model", "outcome": "bio"}])
        );
    }

    /// Its own thread hears the answer late, when the turn has long been blocked itself.
    #[test]
    fn a_search_that_was_dropped_is_recorded_without_what_its_turn_was_told() {
        struct RefusesLate(CancelToken);
        impl ModelExecutor for RefusesLate {
            fn complete(
                &self,
                _: &ModelRequest,
                search: &CancelToken,
            ) -> Result<ModelStream, ModelError> {
                search.cancel();
                let asked = |model: &str| TriedModel {
                    model: model.into(),
                    outcome: "cyber".into(),
                    said: None,
                };
                self.0
                    .set_models_tried(vec![asked("other-model"), asked("its-stand-in")]);
                Err(ModelError::Refused("bio".into()))
            }
        }
        let turn = CancelToken::new();
        let lanes = LaneExecutorRegistry::new(Arc::new(RefusesLate(turn.clone())));
        let sink = Arc::new(ouro_core::telemetry::MemorySink::default());
        let sampler = LaneSampler::new(Arc::new(Mutex::new(Some(lanes))), "inner-model")
            .with_telemetry(sink.clone());
        let request = sampling_request(&ask(0.2), "inner-model").unwrap();
        assert!(sampler.ask(&request, &turn.child()).is_err());
        assert_eq!(
            sink.events()[0].attrs["tried"],
            json!([{"model": "inner-model", "outcome": "bio"}])
        );
        assert_eq!(turn.models_tried().len(), 2, "the turn keeps its own");
    }

    #[test]
    fn a_block_stands_when_no_stand_in_could_be_reached() {
        struct AllOut;
        impl ModelExecutor for AllOut {
            fn complete(
                &self,
                request: &ModelRequest,
                _: &CancelToken,
            ) -> Result<ModelStream, ModelError> {
                if request.fallback.is_some() {
                    return Err(ModelError::Invalid("403".into()));
                }
                Err(ModelError::RefusedForNow {
                    category: "cyber".into(),
                    fallback: Box::new(ouro_core::ModelFallback {
                        from: "inner-model".into(),
                        to: "not-allowed".into(),
                        tried: vec![TriedModel {
                            model: "inner-model".into(),
                            outcome: "cyber".into(),
                            said: None,
                        }],
                        ..Default::default()
                    }),
                })
            }
        }
        let lanes = LaneExecutorRegistry::new(Arc::new(AllOut));
        let sink = Arc::new(ouro_core::telemetry::MemorySink::default());
        let sampler = LaneSampler::new(Arc::new(Mutex::new(Some(lanes))), "inner-model")
            .with_telemetry(sink.clone());
        let request = sampling_request(&ask(0.2), "inner-model").unwrap();
        let error = sampler.ask(&request, &CancelToken::new()).unwrap_err();
        let refused = ModelError::Refused("cyber".into()).to_string();
        assert!(
            error.contains(&refused) && !error.contains("403"),
            "{error}"
        );
        let tried = sink.events()[0].attrs["tried"].as_array().unwrap().len();
        assert_eq!(tried, 2, "each once");
    }

    /// The account may not use the first stand-in, and the second's provider has the last word.
    #[test]
    fn a_stand_in_that_may_not_be_used_is_passed_over_and_the_record_says_so() {
        struct TwoStandIns;
        impl ModelExecutor for TwoStandIns {
            fn complete(
                &self,
                request: &ModelRequest,
                _: &CancelToken,
            ) -> Result<ModelStream, ModelError> {
                match request.fallback.as_ref().map(|f| f.to.as_str()) {
                    None => Err(ModelError::RefusedForNow {
                        category: "cyber".into(),
                        fallback: Box::new(ouro_core::ModelFallback {
                            from: "inner-model".into(),
                            to: "not-allowed".into(),
                            tried: vec![TriedModel {
                                model: "inner-model".into(),
                                outcome: "cyber".into(),
                                said: None,
                            }],
                            then: vec!["older-model".into()],
                            ..Default::default()
                        }),
                    }),
                    Some("not-allowed") => Err(ModelError::Invalid("403".into())),
                    _ => Ok(Box::new(
                        [
                            Ok(ModelEvent::TextDelta("PICKS [1]".into())),
                            Ok(ModelEvent::Stop(StopReason::EndTurn)),
                        ]
                        .into_iter(),
                    )),
                }
            }
        }
        let lanes = LaneExecutorRegistry::new(Arc::new(TwoStandIns));
        let sink = Arc::new(ouro_core::telemetry::MemorySink::default());
        let sampler = LaneSampler::new(Arc::new(Mutex::new(Some(lanes))), "inner-model")
            .with_telemetry(sink.clone());
        let reply = sampler.create_message(&ask(0.2)).unwrap();
        assert_eq!(reply["model"], "older-model");
        let record = &sink.events()[0].attrs;
        assert_eq!(record["answered_by"], "older-model");
        assert!(
            record["tried"].to_string().contains("not-allowed"),
            "{record:?}"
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
