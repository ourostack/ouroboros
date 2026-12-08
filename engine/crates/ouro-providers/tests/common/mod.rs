#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_core::exec::{CancelToken, ModelError, ModelEvent, ModelExecutor, ModelRequest};
use ouro_core::message::Message;
use ouro_providers::FakeTransport;
use serde_json::Value;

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
