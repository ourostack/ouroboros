use ouro_core::exec::{CancelToken, ModelError, ModelEvent, ModelExecutor, ModelRequest};
use ouro_core::message::Message;
use ouro_providers::FakeTransport;
use serde_json::Value;

#[derive(Default)]
pub struct Attempts(pub std::sync::Mutex<Vec<ouro_core::ModelCall>>);

impl ouro_core::ModelCallLog for Attempts {
    fn now_ms(&self) -> u64 {
        1
    }
    fn record(&self, call: ouro_core::ModelCall, ended_ms: Option<u64>) {
        if ended_ms.is_some() {
            self.0.lock().unwrap().push(call);
        }
    }
    fn acted(&self) {}
}

pub fn req(model: &str) -> ModelRequest {
    ModelRequest::new("outward", model, vec![Message::user_text("hi")])
}

pub fn events(exec: &dyn ModelExecutor, request: &ModelRequest) -> Vec<ModelEvent> {
    exec.complete(request, &CancelToken::new())
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

pub fn fail(exec: &dyn ModelExecutor, request: &ModelRequest) -> ModelError {
    match exec.complete(request, &CancelToken::new()) {
        Err(e) => e,
        Ok(stream) => stream
            .collect::<Result<Vec<_>, _>>()
            .expect_err("expected an error"),
    }
}

pub fn body(t: &FakeTransport, index: usize) -> Value {
    t.requests()[index].body_json().unwrap()
}

pub fn text_of(events: &[ModelEvent]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            ModelEvent::TextDelta(t) => Some(t.as_str()),
            _ => None,
        })
        .collect()
}
