//! How much a step may write, on every route a model is reached by.

use crate::common::*;
use ouro_core::exec::{ManualClock, ModelError, ModelExecutor, ModelRequest};
use ouro_core::message::Message;
use ouro_providers::{
    AnthropicConfig, AnthropicProvider, CopilotConfig, CopilotProvider, FakeResponse,
    FakeTransport, OpenAiCompatConfig, OpenAiCompatibleProvider, OpenAiResponsesProvider,
    ResponsesConfig,
};
use serde_json::{Value, json};
use std::sync::Arc;

const MODELS: &str = include_str!("fixtures/copilot_models.json");
const CHAT: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
const RESPONSES: &str = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{}}\n\n";
const MESSAGES: &str = "data: {\"type\":\"message_start\",\"message\":{\"usage\":{}}}\n\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n\
data: {\"type\":\"message_stop\"}\n\n";

struct Route {
    name: &'static str,
    model: &'static str,
    /// All `model` can write, and the window it shares with the prompt.
    most: u64,
    window: usize,
    field: &'static str,
    answer: &'static str,
    transport: Arc<FakeTransport>,
    provider: Box<dyn ModelExecutor>,
}

impl Route {
    /// The limit each request asked for, the listing's own requests aside.
    fn asked(&self) -> Vec<u64> {
        self.transport
            .requests()
            .iter()
            .filter(|r| !r.url.ends_with("/models"))
            .map(|r| r.body_json().unwrap()[self.field].as_u64().unwrap())
            .collect()
    }

    fn answers(&self) {
        self.transport.push(FakeResponse::sse(self.answer));
    }

    fn refuses(&self, status: u16, message: &str) {
        self.transport.push(FakeResponse::json(
            status,
            &json!({"error": {"type": "invalid_request_error", "message": message}}),
        ));
    }
}

fn routes() -> Vec<Route> {
    let route = |name, model, most, window, field, answer, provider: Provider| {
        let transport = Arc::new(FakeTransport::new());
        transport.route("/models", FakeResponse::new(200, MODELS));
        Route {
            name,
            model,
            most,
            window,
            field,
            answer,
            provider: provider(transport.clone()),
            transport,
        }
    };
    type Provider = fn(Arc<FakeTransport>) -> Box<dyn ModelExecutor>;
    let copilot: Provider = |t| {
        let clock = Arc::new(ManualClock::new(1_000));
        Box::new(CopilotProvider::new(CopilotConfig::new("k"), t, clock))
    };
    vec![
        route(
            "anthropic",
            "claude-sonnet-4-5",
            64_000,
            200_000,
            "max_tokens",
            MESSAGES,
            |t| Box::new(AnthropicProvider::new(AnthropicConfig::new("k"), t)),
        ),
        route(
            "openai chat",
            "o3",
            100_000,
            200_000,
            "max_completion_tokens",
            CHAT,
            |t| {
                Box::new(OpenAiCompatibleProvider::new(
                    OpenAiCompatConfig::openai("k"),
                    t,
                ))
            },
        ),
        route(
            "responses",
            "o4-mini",
            100_000,
            200_000,
            "max_output_tokens",
            RESPONSES,
            |t| {
                Box::new(OpenAiResponsesProvider::new(
                    ResponsesConfig::openai("k"),
                    t,
                ))
            },
        ),
        route(
            "copilot messages",
            "claude-sonnet-4.5",
            64_000,
            200_000,
            "max_tokens",
            MESSAGES,
            copilot,
        ),
        route(
            "copilot responses",
            "gpt-5-codex",
            128_000,
            400_000,
            "max_output_tokens",
            RESPONSES,
            copilot,
        ),
        route(
            "copilot chat",
            "gemini-4-neon",
            65_536,
            1_048_576,
            "max_tokens",
            CHAT,
            copilot,
        ),
    ]
}

fn long(model: &str, tokens: usize) -> ModelRequest {
    // Three bytes to a token, as the room is worked out.
    let text = "abc".repeat(tokens);
    ModelRequest::new("outward", model, vec![Message::user_text(text)])
}

#[test]
fn a_step_may_write_all_its_model_can_unless_its_lane_says_less() {
    for r in routes() {
        r.answers();
        assert_eq!(text_of(&events(&*r.provider, &req(r.model))), "ok");
        let mut set = req(r.model);
        set.max_tokens = Some(20_000);
        r.answers();
        events(&*r.provider, &set);
        assert_eq!(r.asked(), [r.most, 20_000], "{}", r.name);
    }
}

#[test]
fn a_long_conversation_leaves_the_step_the_room_its_window_has() {
    for r in routes() {
        r.answers();
        events(&*r.provider, &long(r.model, r.window - 40_000));
        r.answers();
        events(&*r.provider, &long(r.model, r.window - 1_000));
        let asked = r.asked();
        assert!(
            (39_900..=40_000).contains(&asked[0]),
            "{}: {asked:?}",
            r.name
        );
        assert_eq!(asked[1], 16_384, "{}", r.name);
    }
}

#[test]
fn a_refused_limit_is_asked_once_more_at_the_default() {
    for r in routes() {
        for (status, why) in [
            (
                400,
                "input length and `max_tokens` exceed context limit: 150000 + 64000 > 200000",
            ),
            (
                400,
                "This model's maximum context length is 200000 tokens. However, you requested 210000 tokens (110000 in the messages, 100000 in the completion).",
            ),
            (
                400,
                "max_output_tokens is too large: 128000. This model supports at most 32768",
            ),
            (
                402,
                "This request requires more credits, or fewer max_tokens. You requested up to 64000 tokens, but can only afford 20000",
            ),
            (
                429,
                "Request too large for o3 on tokens per min (TPM): Limit 30000, Requested 100010. The input or output tokens must be reduced in order to run successfully.",
            ),
        ] {
            let before = r.asked().len();
            r.refuses(status, why);
            r.answers();
            assert_eq!(text_of(&events(&*r.provider, &req(r.model))), "ok", "{why}");
            assert_eq!(r.asked()[before..], [r.most, 16_384], "{}: {why}", r.name);
        }
    }
}

#[test]
fn a_limit_the_lane_set_or_a_refusal_over_something_else_is_not_asked_again() {
    let over = "input length and `max_tokens` exceed context limit: 190000 + 20000 > 200000";
    for r in routes() {
        let mut set = req(r.model);
        set.max_tokens = Some(20_000);
        r.refuses(400, over);
        assert!(matches!(
            fail(&*r.provider, &set),
            ModelError::ContextOverflow(_)
        ));
        r.refuses(400, "prompt is too long: 210000 tokens > 200000 maximum");
        assert!(matches!(
            fail(&*r.provider, &req(r.model)),
            ModelError::ContextOverflow(_)
        ));
        r.refuses(400, "messages: text content blocks must be non-empty");
        assert!(matches!(
            fail(&*r.provider, &req(r.model)),
            ModelError::InvalidRequest(_)
        ));
        // Still refused at the default limit: the conversation itself is what has to shrink.
        r.refuses(400, over);
        r.refuses(400, over);
        assert!(matches!(
            fail(&*r.provider, &req(r.model)),
            ModelError::ContextOverflow(_)
        ));
        assert_eq!(
            r.asked(),
            [20_000, r.most, r.most, r.most, 16_384],
            "{}",
            r.name
        );
    }
}

#[test]
fn a_model_nobody_knows_keeps_the_default() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(MESSAGES));
    let p = AnthropicProvider::new(AnthropicConfig::new("k"), t.clone());
    events(&p, &req("made-up-model"));
    let sent: Value = body(&t, 0);
    assert_eq!(sent["max_tokens"], json!(16_384));
}
