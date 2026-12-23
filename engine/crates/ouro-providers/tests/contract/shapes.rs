//! Stored-history shapes every provider must accept once `ModelRequest::sendable()` has
//! normalized them. Each is a `Vec<Message>` the way the daemon stores a conversation, with
//! synthetic text only (never real user data).
//!
//! A shape found in production later is one more `shape(...)` line in [`shapes`]: the offline
//! test (`tests/provider_contract.rs`) checks it in every `cargo test`, and the daily live check
//! (`examples/provider_contract.rs`, `.github/workflows/provider-contract.yml`) sends it to each
//! provider the secret has credentials for.

use ouro_core::exec::ModelRequest;
use ouro_core::message::{ContentBlock, Message, SILENT_REPLY, ToolDescriptor};
use serde_json::{Value, json};

/// A 1x1 transparent PNG.
pub const TINY_PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
/// The same bytes labelled with a mime type image APIs do not take.
pub const HEIC_IMAGE: &str = "data:image/heic;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

pub struct Shape {
    pub name: &'static str,
    pub messages: Vec<Message>,
}

fn shape(name: &'static str, messages: Vec<Message>) -> Shape {
    Shape { name, messages }
}

fn user(text: &str) -> Message {
    Message::user_text(text)
}

fn assistant(text: &str) -> Message {
    Message::assistant_text(text)
}

fn call(id: &str, input: Value) -> ContentBlock {
    ContentBlock::tool_use(id, "lookup", input)
}

fn result(id: &str, content: &str) -> ContentBlock {
    ContentBlock::tool_result(id, content, false)
}

fn image(handle: &str, mime: &str) -> ContentBlock {
    ContentBlock::media(handle, mime, Some("synthetic test image".into()))
}

/// Every shape, in one place. Each ends with a user message, as a turn's request does.
pub fn shapes() -> Vec<Shape> {
    vec![
        shape(
            "blank_assistant_text",
            vec![
                user("synthetic question one"),
                assistant(""),
                user("synthetic question two"),
            ],
        ),
        shape(
            "whitespace_assistant_text",
            vec![
                user("synthetic question one"),
                assistant("\n"),
                Message::assistant(vec![ContentBlock::text(" \t"), ContentBlock::text("  ")]),
                user("synthetic question two"),
            ],
        ),
        shape(
            "no_reply_assistant_text",
            vec![
                user("synthetic thanks"),
                assistant(SILENT_REPLY),
                user("synthetic follow-up"),
            ],
        ),
        shape(
            "tool_call_without_result_then_user_text",
            vec![
                user("synthetic request"),
                Message::assistant(vec![call("toolu_pending", json!({"q": "synthetic"}))]),
                user("synthetic message while the call waited"),
            ],
        ),
        shape(
            "tool_result_whose_call_is_gone",
            vec![
                user("synthetic request"),
                assistant("synthetic answer"),
                Message::user(vec![result("toolu_gone", "synthetic output")]),
                user("synthetic follow-up"),
            ],
        ),
        shape(
            "duplicate_tool_ids",
            vec![
                user("synthetic request"),
                Message::assistant(vec![call("call_0", json!({"q": "one"}))]),
                Message::user(vec![result("call_0", "synthetic output one")]),
                Message::assistant(vec![call("call_0", json!({"q": "two"}))]),
                Message::user(vec![result("call_0", "synthetic output two")]),
                assistant("synthetic answer"),
                user("synthetic follow-up"),
            ],
        ),
        shape(
            "dotted_tool_id",
            vec![
                user("synthetic request"),
                Message::assistant(vec![call("a.b", json!({"q": "synthetic"}))]),
                Message::user(vec![result("a.b", "synthetic output")]),
                assistant("synthetic answer"),
                user("synthetic follow-up"),
            ],
        ),
        shape(
            "null_tool_input",
            vec![
                user("synthetic request"),
                Message::assistant(vec![call("toolu_null", Value::Null)]),
                Message::user(vec![result("toolu_null", "synthetic output")]),
                user("synthetic follow-up"),
            ],
        ),
        shape(
            "string_tool_input",
            vec![
                user("synthetic request"),
                Message::assistant(vec![call("toolu_string", json!("synthetic raw input"))]),
                Message::user(vec![result("toolu_string", "synthetic output")]),
                user("synthetic follow-up"),
            ],
        ),
        shape(
            "thinking_from_another_provider",
            vec![
                user("synthetic request"),
                Message::assistant(vec![
                    ContentBlock::Thinking {
                        provider: "openai-codex".into(),
                        thinking: "synthetic reasoning".into(),
                        signature: Some("c3ludGhldGljLXNpZ25hdHVyZQ==".into()),
                    },
                    ContentBlock::text("synthetic answer"),
                ]),
                user("synthetic follow-up"),
            ],
        ),
        shape(
            "anthropic_thinking_signed_elsewhere",
            vec![
                user("synthetic request"),
                Message::assistant(vec![
                    ContentBlock::Thinking {
                        provider: "anthropic".into(),
                        thinking: "synthetic reasoning".into(),
                        signature: Some("c3ludGhldGljLXNpZ25hdHVyZQ==".into()),
                    },
                    ContentBlock::text("synthetic answer"),
                ]),
                user("synthetic follow-up"),
            ],
        ),
        shape(
            "consecutive_user_messages",
            vec![
                user("synthetic one"),
                user("synthetic two"),
                user("synthetic three"),
            ],
        ),
        shape(
            "starts_with_assistant",
            vec![
                assistant("synthetic greeting sent first"),
                user("synthetic reply"),
            ],
        ),
        // What a trim leaves of a long tool run (docs/design/context.md).
        shape(
            "starts_with_a_tool_call",
            vec![
                Message::assistant(vec![call("toolu_first", json!({"q": "synthetic"}))]),
                Message::user(vec![
                    result("toolu_first", "synthetic output"),
                    ContentBlock::text("synthetic text sent meanwhile"),
                ]),
                assistant("synthetic answer"),
                user("synthetic follow-up"),
            ],
        ),
        shape(
            "small_image",
            vec![Message::user(vec![
                image(TINY_PNG, "image/png"),
                ContentBlock::text("synthetic: what colour is this?"),
            ])],
        ),
        shape(
            "unsupported_image_mime",
            vec![Message::user(vec![
                image(HEIC_IMAGE, "image/heic"),
                ContentBlock::text("synthetic: what is this?"),
            ])],
        ),
        shape(
            "unloadable_media_handle",
            vec![Message::user(vec![
                image("media-123", "image/png"),
                ContentBlock::text("synthetic: what is this?"),
            ])],
        ),
        shape(
            "image_over_ten_mb_of_base64",
            vec![Message::user(vec![
                image(
                    &format!("data:image/png;base64,{}", "A".repeat(10_000_004)),
                    "image/png",
                ),
                ContentBlock::text("synthetic: what is this?"),
            ])],
        ),
        shape(
            "block_type_from_a_newer_version",
            vec![
                Message::user(vec![
                    ContentBlock::Unknown(json!({"type": "synthetic_future_block"})),
                    ContentBlock::text("synthetic question"),
                ]),
                Message::assistant(vec![ContentBlock::Unknown(
                    json!({"type": "synthetic_future_block"}),
                )]),
                user("synthetic follow-up"),
            ],
        ),
        shape(
            "blank_tool_result",
            vec![
                user("synthetic request"),
                Message::assistant(vec![call("toolu_blank", json!({"q": "synthetic"}))]),
                Message::user(vec![result("toolu_blank", " \n")]),
                user("synthetic follow-up"),
            ],
        ),
    ]
}

/// The tool every shape's calls name: production requests always carry their tools, and
/// Anthropic refuses a `tool_use` block in a request that defines no tools.
pub fn tools() -> Vec<ToolDescriptor> {
    vec![ToolDescriptor::new(
        "lookup",
        "Looks something up (synthetic test tool).",
        json!({"type": "object", "properties": {"q": {"type": "string"}}}),
    )]
}

/// The request a turn would send for `shape` on `model`, with a tiny output budget.
pub fn request(model: &str, shape: &Shape) -> ModelRequest {
    let mut req = ModelRequest::new("outward", model, shape.messages.clone());
    req.tools = tools();
    req.max_tokens = 16;
    req
}
