use crate::common::*;
use ouro_core::{CacheControl, ContentBlock, Message, ToolDescriptor};
use ouro_mind::bundle::ContextSettings;
use ouro_mind::{Bundle, ContextBudget, PromptInput, assemble};
use serde_json::json;
use tempfile::tempdir;

fn load() -> (tempfile::TempDir, Bundle) {
    let dir = tempdir().unwrap();
    let root = dir.path().join("testagent.ouro");
    v1_bundle(&root, &agent_json());
    let b = Bundle::load(&root).unwrap();
    (dir, b)
}

fn tool(name: &str) -> ToolDescriptor {
    ToolDescriptor::new(name, "d", json!({"type": "object"}))
}

fn marked(messages: &[Message]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (mi, m) in messages.iter().enumerate() {
        for (bi, b) in m.content.iter().enumerate() {
            let has = matches!(
                b,
                ContentBlock::Text {
                    cache_control: Some(_),
                    ..
                } | ContentBlock::ToolResult {
                    cache_control: Some(_),
                    ..
                }
            );
            if has {
                out.push((mi, bi));
            }
        }
    }
    out
}

fn budget() -> ContextBudget {
    ContextBudget::new(10_000, 20)
}

#[test]
fn stable_system_block_is_cached_psyche_in_order_then_instructions() {
    let (_d, b) = load();
    let msgs = vec![Message::user_text("hi")];
    let mut input = PromptInput::new(&b, "STATIC RULES", vec![], &msgs, budget());
    input.volatile_context = Some("now: noon");
    let p = assemble(&input);
    assert_eq!(p.system.len(), 2);
    assert_eq!(p.system[0].cache_control, Some(CacheControl::ephemeral()));
    assert_eq!(p.system[1].cache_control, None);
    assert_eq!(p.system[1].text, "now: noon");
    let t = &p.system[0].text;
    let at = |s: &str| t.find(s).unwrap();
    assert!(at("soul text\nline two\n") < at("identity text"));
    assert!(at("identity text") < at("lore text"));
    assert!(at("lore text") < at("aspirations text"));
    assert!(at("aspirations text") < at("STATIC RULES"));
    assert_eq!(p.breakpoints.system_block, 0);
}

#[test]
fn tool_catalog_breakpoint_orders_core_before_deferred_and_digests_the_prefix() {
    let (_d, b) = load();
    let msgs = vec![Message::user_text("hi")];
    let tools = vec![tool("zeta").deferred(), tool("beta"), tool("alpha")];
    let p = assemble(&PromptInput::new(&b, "", tools.clone(), &msgs, budget()));
    let names: Vec<_> = p.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "beta", "zeta"]);
    let bp = &p.breakpoints.tools;
    assert_eq!((bp.tool_count, bp.last_tool.as_deref()), (2, Some("beta")));
    assert_eq!(bp.cache_control, Some(CacheControl::ephemeral()));

    let same = assemble(&PromptInput::new(
        &b,
        "",
        tools.into_iter().rev().collect(),
        &msgs,
        budget(),
    ));
    assert_eq!(same.breakpoints.tools.digest, bp.digest);
    let visible = assemble(&PromptInput::new(
        &b,
        "",
        vec![tool("alpha"), tool("beta")],
        &msgs,
        budget(),
    ));
    assert_eq!(visible.breakpoints.tools, *bp);
    assert_eq!(visible.budget, p.budget);
    let more = assemble(&PromptInput::new(
        &b,
        "",
        vec![tool("new")],
        &msgs,
        budget(),
    ));
    assert_ne!(more.breakpoints.tools.digest, bp.digest);
    let none = assemble(&PromptInput::new(&b, "", vec![], &msgs, budget()));
    assert_eq!(none.breakpoints.tools.cache_control, None);
}

#[test]
fn conversation_checkpoint_marks_the_last_stable_block_before_the_volatile_suffix() {
    let (_d, b) = load();
    let msgs = vec![
        Message::user_text("q1"),
        Message::assistant(vec![ContentBlock::tool_use("t1", "read", json!({}))]),
        Message::user(vec![ContentBlock::tool_result("t1", "out", false)]),
        Message::assistant_text("a1"),
        Message::user_text("current"),
    ];
    let p = assemble(&PromptInput::new(&b, "", vec![], &msgs, budget()));
    assert_eq!(p.breakpoints.conversation, Some((3, 0)));
    assert_eq!(marked(&p.messages), vec![(3, 0)]);
    assert_eq!(
        msgs[3].content[0],
        ContentBlock::text("a1"),
        "input is not mutated"
    );
}

#[test]
fn checkpoint_skips_blocks_that_cannot_carry_a_breakpoint_and_clears_stale_marks() {
    let (_d, b) = load();
    let mut stale = Message::user_text("old");
    if let ContentBlock::Text { cache_control, .. } = &mut stale.content[0] {
        *cache_control = Some(CacheControl::ephemeral());
    }
    let msgs = vec![
        stale,
        Message::assistant(vec![
            ContentBlock::text("thinking out loud"),
            ContentBlock::tool_use("t", "x", json!({})),
        ]),
        Message::user_text("current"),
    ];
    let p = assemble(&PromptInput::new(&b, "", vec![], &msgs, budget()));
    assert_eq!(marked(&p.messages), vec![(1, 0)]);

    let only_current = vec![Message::user_text("current")];
    let p = assemble(&PromptInput::new(&b, "", vec![], &only_current, budget()));
    assert_eq!(p.breakpoints.conversation, None);
    assert!(marked(&p.messages).is_empty());
}

#[test]
fn budget_reports_deterministic_ratio_and_state() {
    let (_d, b) = load();
    let big = "x".repeat(4 * 8_000);
    let msgs = vec![Message::user_text(big), Message::user_text("now")];
    let input = PromptInput::new(&b, "RULES", vec![tool("a")], &msgs, budget());
    let (p1, p2) = (assemble(&input), assemble(&input));
    assert_eq!(p1.budget, p2.budget);
    assert!(
        p1.budget.ratio > 0.8 && p1.budget.ratio < 0.9,
        "{}",
        p1.budget.ratio
    );
    assert!(!p1.budget.trims, "over the target, and under maxTokens");
    assert_eq!(p1.budget.target_tokens, 8_000);
    assert_eq!(p1.budget.context_window, 10_000);

    let small = vec![Message::user_text("hi")];
    assert!(
        !assemble(&PromptInput::new(&b, "", vec![], &small, budget()))
            .budget
            .trims
    );
    let huge = vec![
        Message::user_text("x".repeat(4 * 10_500)),
        Message::user_text("now"),
    ];
    let over = assemble(&PromptInput::new(&b, "", vec![], &huge, budget())).budget;
    assert!(over.trims);
    assert_eq!(over.headroom_tokens, 0);
}

#[test]
fn a_trim_starts_past_max_tokens_and_stops_the_margin_below_it() {
    assert_eq!(ContextBudget::new(200_000, 20).trims_past(), 200_000);
    assert_eq!(ContextBudget::new(200_000, 20).target_tokens(), 160_000);
    assert_eq!(ContextBudget::new(100_000, 0).target_tokens(), 100_000);
    assert_eq!(ContextBudget::new(100_000, 100).target_tokens(), 0);
    assert_eq!(ContextBudget::new(100_000, 250).context_margin, 100);
    // The margin is of the chat's room: no trim shortens the 150,000.
    let fixed = ContextBudget::new(200_000, 50).with_fixed(150_000);
    assert_eq!(
        (fixed.trims_past(), fixed.target_tokens()),
        (200_000, 175_000)
    );
}

#[test]
fn a_model_keeps_room_to_answer() {
    let settings = |max_tokens| ContextSettings {
        max_tokens,
        ..ContextSettings::default()
    };
    let trims_past =
        |window, reply, max| ContextBudget::for_model(window, reply, &settings(max)).trims_past();
    assert_eq!(trims_past(200_000, 16_000, None), 184_000);
    assert_eq!(trims_past(200_000, 16_000, Some(500_000)), 184_000);
    assert_eq!(trims_past(200_000, 16_000, Some(190_000)), 184_000);
    assert_eq!(trims_past(200_000, 16_000, Some(100_000)), 100_000);
    // A small model that is asked for a longer answer than its window holds.
    assert_eq!(trims_past(8_000, 16_000, None), 4_000);
}

/// With no room at all, every turn would wipe the chat.
#[test]
fn a_fixed_part_over_max_tokens_leaves_the_chat_some_room() {
    let settings = ContextSettings {
        max_tokens: Some(80_000),
        ..ContextSettings::default()
    };
    let budget = ContextBudget::for_model(200_000, 16_000, &settings);
    let trims_past = |fixed| budget.clone().with_fixed(fixed).trims_past();
    assert_eq!(trims_past(50_000), 80_000);
    assert_eq!(trims_past(90_000), 110_000);
    assert_eq!(
        trims_past(180_000),
        190_000,
        "the chat and the answer share what the model has left"
    );
    let refused = budget.clone().with_fixed(180_000).after_refusal();
    assert!(
        refused.target_tokens() <= 184_000,
        "the cut request leaves room for the whole answer"
    );
    let full = budget.clone().with_fixed(210_000);
    assert!(
        full.refused_tokens(None) > full.trims_past(),
        "a refused request is still cut"
    );
    let whole = ContextBudget::for_model(200_000, 16_000, &ContextSettings::default());
    assert_eq!(whole.refused_tokens(Some(150_000)), 200_000);
    assert_eq!(whole.refused_tokens(Some(230_000)), 230_000);
    assert_eq!(whole.refused_tokens(None), 2 * 184_000);
    assert!(whole.explains_refusal(150_000));
    assert!(!whole.explains_refusal(900));
}

#[test]
fn assembled_prompt_converts_into_a_model_request() {
    let (_d, b) = load();
    let msgs = vec![Message::user_text("hi")];
    let req = assemble(&PromptInput::new(&b, "", vec![tool("a")], &msgs, budget()))
        .into_request("outward", "model-a", 512);
    assert_eq!(
        (req.lane.as_str(), req.model.as_str(), req.max_tokens),
        ("outward", "model-a", Some(512))
    );
    assert_eq!((req.tools.len(), req.messages.len()), (1, 1));
}
