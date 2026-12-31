//! How much a step may write, on every route a model is reached by.

use crate::common::*;
use ouro_core::exec::{
    CancelToken, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest, StopReason,
    SystemBlock,
};
use ouro_core::message::{ContentBlock, Message, ToolDescriptor};
use ouro_providers::{
    AnthropicConfig, AnthropicProvider, CopilotConfig, CopilotProvider, FakeResponse,
    FakeTransport, HttpRequest, HttpResponse, HttpTransport, OpenAiCompatConfig,
    OpenAiCompatibleProvider, OpenAiResponsesProvider, ResponsesConfig, TransportError,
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
fn the_system_text_and_the_tools_take_room_too() {
    for r in routes() {
        let mut full = req(r.model);
        let filler = "abc".repeat((r.window - 40_000) / 2);
        full.system = vec![SystemBlock::plain(&filler)];
        full.tools = vec![ToolDescriptor::new(
            "t",
            "d",
            json!({"type": "object", "description": filler}),
        )];
        r.answers();
        events(&*r.provider, &full);
        let asked = r.asked()[0];
        assert!((39_900..=40_000).contains(&asked), "{}: {asked}", r.name);

        // A tool the turn has only the name of takes none.
        let mut search = ToolDescriptor::new("find_tools", "d", json!({"type": "object"}));
        search.is_tool_search = true;
        let hidden = json!({"type": "object", "description": filler});
        full.tools
            .extend([search, ToolDescriptor::new("h", "d", hidden).deferred()]);
        r.answers();
        events(&*r.provider, &full);
        let asked = r.asked()[1];
        assert!((39_500..=40_000).contains(&asked), "{}: {asked}", r.name);
    }
}

const OVER: &str = "input length and `max_tokens` exceed context limit: 150000 + 64000 > 200000";

#[test]
fn a_refused_limit_is_asked_once_more_at_the_default() {
    let said =
        |message: &str| json!({"error": {"type": "invalid_request_error", "message": message}});
    let refusals = [
        (400, said(OVER)),
        (
            400,
            said(
                "This endpoint's maximum context length is 200000 tokens. However, you requested about 204000 tokens (140000 of text input, 64000 in the output).",
            ),
        ),
        (
            400,
            said("max_output_tokens is too large: 128000. This model supports at most 32768"),
        ),
        (
            400,
            json!({"error": {"message": "Provider returned error", "code": 400, "metadata": {"raw": "max_tokens: 64000 > 32000"}}}),
        ),
        (
            402,
            said(
                "This request requires more credits, or fewer max_tokens. You requested up to 64000 tokens, but can only afford 20000",
            ),
        ),
        (
            429,
            said(
                "Request too large for o3 on tokens per min (TPM): Limit 30000, Requested 100010. The input or output tokens must be reduced in order to run successfully.",
            ),
        ),
        (
            429,
            said(
                "Requests to this deployment have exceeded token rate limit of your current tier. Please retry after 26 seconds.",
            ),
        ),
    ];
    for r in routes() {
        for (status, body) in &refusals {
            let before = r.asked().len();
            r.transport.push(FakeResponse::json(*status, body));
            r.answers();
            assert_eq!(
                text_of(&events(&*r.provider, &req(r.model))),
                "ok",
                "{body}"
            );
            assert_eq!(r.asked()[before..], [r.most, 16_384], "{}: {body}", r.name);
        }
    }
}

#[test]
fn a_limit_refused_inside_the_stream_is_asked_once_more_too() {
    for r in routes() {
        let error =
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": OVER}});
        r.transport
            .push(FakeResponse::sse(&format!("data: {error}\n\n")));
        r.answers();
        assert_eq!(
            text_of(&events(&*r.provider, &req(r.model))),
            "ok",
            "{}",
            r.name
        );
        assert_eq!(r.asked(), [r.most, 16_384], "{}", r.name);
    }
}

#[test]
fn a_limit_the_lane_set_or_a_refusal_over_something_else_is_not_asked_again() {
    for r in routes() {
        let mut set = req(r.model);
        set.max_tokens = Some(20_000);
        r.refuses(400, OVER);
        assert!(matches!(
            fail(&*r.provider, &set),
            ModelError::ContextOverflow(_)
        ));
        r.refuses(400, "messages: text content blocks must be non-empty");
        assert!(matches!(
            fail(&*r.provider, &req(r.model)),
            ModelError::InvalidRequest(_)
        ));
        for busy in [
            "Rate limit reached for o3 on tokens per min (TPM): Limit 200000, Used 190000, Requested 20000. Please try again in 3s.",
            "This request would exceed your organization's rate limit of 30,000 input tokens per minute",
        ] {
            r.refuses(429, busy);
            assert!(matches!(
                fail(&*r.provider, &req(r.model)),
                ModelError::RateLimited { .. }
            ));
        }
        assert_eq!(r.asked(), [20_000, r.most, r.most, r.most], "{}", r.name);
        // Refused at the default limit as well: the conversation itself is what has to shrink.
        r.refuses(400, OVER);
        r.refuses(400, "prompt is too long: 210000 tokens > 200000 maximum");
        assert_eq!(
            fail(&*r.provider, &req(r.model)),
            ModelError::ContextOverflow(
                "prompt is too long: 210000 tokens > 200000 maximum".into()
            ),
            "{}",
            r.name
        );
        assert_eq!(r.asked()[4..], [r.most, 16_384], "{}", r.name);
    }
}

/// Gives up on the request while the provider is refusing it.
struct GivenUpOn(FakeTransport, CancelToken);

impl HttpTransport for GivenUpOn {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        self.1.cancel();
        self.0.send(req)
    }
}

#[test]
fn a_refused_request_the_turn_gave_up_on_is_not_asked_again() {
    let cancel = CancelToken::new();
    let t = Arc::new(GivenUpOn(FakeTransport::new(), cancel.clone()));
    t.0.push(FakeResponse::json(
        400,
        &json!({"error": {"type": "invalid_request_error", "message": OVER}}),
    ));
    t.0.push(FakeResponse::sse(MESSAGES));
    let provider = AnthropicProvider::new(AnthropicConfig::new("k"), t.clone());
    let answer = provider.complete(&req("claude-sonnet-4-5"), &cancel);
    assert!(matches!(answer, Err(ModelError::Cancelled)));
    assert_eq!(t.0.requests().len(), 1);
}

#[test]
fn a_listing_never_lowers_a_direct_routes_limit() {
    let t = Arc::new(FakeTransport::new());
    t.route(
        "/models",
        FakeResponse::json(
            200,
            &json!({"data": [
                {"id": "grok-listed-low", "capabilities": {"limits": {"max_output_tokens": 2_000}}, "supported_endpoints": ["/chat/completions"]},
                {"id": "grok-listed-high", "capabilities": {"limits": {"max_output_tokens": 60_000}}, "supported_endpoints": ["/chat/completions"]},
                {"id": "homemade-1", "capabilities": {"limits": {"max_output_tokens": 50_000}}, "supported_endpoints": ["/chat/completions"]}
            ]}),
        ),
    );
    t.route("/chat/completions", FakeResponse::sse(CHAT));
    let copilot = CopilotProvider::new(
        CopilotConfig::new("k"),
        t.clone(),
        Arc::new(ManualClock::new(1_000)),
    );
    events(&copilot, &req("grok-listed-low"));
    let limit = || t.last_request().unwrap().body_json().unwrap()["max_tokens"].clone();
    assert_eq!(limit(), json!(2_000));

    let direct = OpenAiCompatibleProvider::new(
        OpenAiCompatConfig::generic("compat", "https://compat.test/v1", "k"),
        t.clone(),
    );
    for (model, set, sent) in [
        ("grok-listed-low", Some(30_000), 30_000),
        ("grok-listed-low", None, 32_768),
        ("grok-listed-high", None, 60_000),
        ("grok-listed-high", Some(50_000), 32_768),
        ("homemade-1", Some(60_000), 60_000),
        ("homemade-1", None, 50_000),
    ] {
        let mut r = req(model);
        r.max_tokens = set;
        events(&direct, &r);
        assert_eq!(limit(), json!(sent), "{model} {set:?}");
    }
}

#[test]
fn a_claude_step_that_fills_its_window_is_cut_and_not_finished() {
    let start = "data: {\"type\":\"message_start\",\"message\":{\"usage\":{}}}\n\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"c\",\"name\":\"write_file\",\"input\":{}}}\n\n";
    let half = "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n";
    let end = "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"model_context_window_exceeded\"},\"usage\":{\"output_tokens\":1}}\n\n\
data: {\"type\":\"message_stop\"}\n\n";
    for r in routes().iter().filter(|r| r.answer == MESSAGES) {
        for (sent, got) in [(half, "{\"path\":"), ("", "")] {
            r.transport
                .push(FakeResponse::sse(&format!("{start}{sent}{end}")));
            let ev = events(&*r.provider, &req(r.model));
            assert!(
                ev.contains(&ModelEvent::Block(ContentBlock::tool_use(
                    "c",
                    "write_file",
                    json!(got)
                ))),
                "{}: {ev:?}",
                r.name
            );
            assert_eq!(ev.last(), Some(&ModelEvent::Stop(StopReason::MaxTokens)));
        }
        r.transport.push(FakeResponse::sse(
            &MESSAGES.replace("end_turn", "model_context_window_exceeded"),
        ));
        let ev = events(&*r.provider, &req(r.model));
        assert_eq!(ev.last(), Some(&ModelEvent::Stop(StopReason::MaxTokens)));
    }
}

/// A turn lets a waiting message go only on a whole `SEND`, so one cut off must never look whole.
#[test]
fn a_short_answer_cut_at_the_limit_is_cut_on_every_route() {
    let cut = "{\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}";
    for r in routes() {
        let answer = (r.answer.replace("\"ok\"", "\"SEND\""))
            .replace("\"stop\"", "\"length\"")
            .replace("end_turn", "max_tokens")
            .replace("response.completed", "response.incomplete")
            .replace("\"response\":{}", &format!("\"response\":{cut}"));
        r.transport.push(FakeResponse::sse(&answer));
        let ev = events(&*r.provider, &req(r.model));
        let text = ev.iter().filter_map(|ev| match ev {
            ModelEvent::TextDelta(text) => Some(text.as_str()),
            _ => None,
        });
        assert_eq!(text.collect::<String>(), "SEND", "{}", r.name);
        let stop = ModelEvent::Stop(StopReason::MaxTokens);
        assert_eq!(ev.last(), Some(&stop), "{}", r.name);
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

#[test]
fn a_request_asked_again_with_less_room_is_recorded_as_two_calls() {
    for route in routes() {
        route.refuses(400, OVER);
        route.answers();
        let attempts = Arc::new(Attempts::default());
        let cancel = CancelToken::new().with_model_calls(attempts.clone());
        (route.provider)
            .complete(&req(route.model), &cancel)
            .and_then(ouro_core::collect_response)
            .unwrap();
        assert_eq!(route.asked().len(), 2, "{}", route.name);
        assert_eq!(attempts.0.lock().unwrap().len(), 2, "{}", route.name);
    }
}
