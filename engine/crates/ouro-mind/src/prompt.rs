//! Prompt assembly with explicit cache breakpoints (RFC 0001 §4.1) and budgeting.

use crate::budget::{BudgetReport, ContextBudget};
use crate::bundle::Bundle;
use ouro_core::{
    CacheControl, ContentBlock, Message, ModelRequest, SystemBlock, ToolDescriptor, estimate_tokens,
};
use sha2::{Digest, Sha256};

/// Breakpoint 2: the tool catalog prefix. Providers that cache tools mark `last_tool`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCatalogBreakpoint {
    pub tool_count: usize,
    pub last_tool: Option<String>,
    /// SHA-256 over the catalog in assembled order: changes exactly when the prefix changes.
    pub digest: String,
    pub cache_control: Option<CacheControl>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheBreakpoints {
    /// Breakpoint 1: index into `system` of the stable psyche + instructions block.
    pub system_block: usize,
    pub tools: ToolCatalogBreakpoint,
    /// Breakpoint 3: `(message index, block index)` of the rolling conversation checkpoint.
    pub conversation: Option<(usize, usize)>,
}

#[derive(Debug, Clone)]
pub struct PromptInput<'a> {
    pub bundle: &'a Bundle,
    pub static_instructions: &'a str,
    /// Per-turn text (time, sense context). Never cached.
    pub volatile_context: Option<&'a str>,
    pub tools: Vec<ToolDescriptor>,
    pub messages: &'a [Message],
    /// Trailing messages that form the volatile suffix after the checkpoint (default 1: the
    /// current turn).
    pub volatile_suffix: usize,
    pub budget: ContextBudget,
}

impl<'a> PromptInput<'a> {
    pub fn new(
        bundle: &'a Bundle,
        static_instructions: &'a str,
        tools: Vec<ToolDescriptor>,
        messages: &'a [Message],
        budget: ContextBudget,
    ) -> Self {
        Self {
            bundle,
            static_instructions,
            volatile_context: None,
            tools,
            messages,
            volatile_suffix: 1,
            budget,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AssembledPrompt {
    pub system: Vec<SystemBlock>,
    pub tools: Vec<ToolDescriptor>,
    pub messages: Vec<Message>,
    pub breakpoints: CacheBreakpoints,
    pub budget: BudgetReport,
}

impl AssembledPrompt {
    pub fn into_request(self, lane: &str, model: &str, max_tokens: u32) -> ModelRequest {
        ModelRequest {
            lane: lane.into(),
            model: model.into(),
            system: self.system,
            messages: self.messages,
            tools: self.tools,
            max_tokens,
            thinking: None,
        }
    }
}

/// Psyche files verbatim in their fixed order, then the static instructions.
pub fn stable_system_text(bundle: &Bundle, static_instructions: &str) -> String {
    let mut parts: Vec<String> = bundle
        .psyche
        .iter()
        .map(|f| format!("<!-- psyche/{} -->\n{}", f.name, f.content))
        .collect();
    if !static_instructions.is_empty() {
        parts.push(static_instructions.to_string());
    }
    parts.join("\n\n")
}

fn clear_cache_marks(messages: &mut [Message]) {
    for block in messages.iter_mut().flat_map(|m| m.content.iter_mut()) {
        match block {
            ContentBlock::Text { cache_control, .. }
            | ContentBlock::ToolResult { cache_control, .. } => *cache_control = None,
            _ => {}
        }
    }
}

/// Marks the last cacheable block of the last stable message, searching backwards.
fn mark_checkpoint(messages: &mut [Message], stable_len: usize) -> Option<(usize, usize)> {
    for mi in (0..stable_len).rev() {
        for bi in (0..messages[mi].content.len()).rev() {
            match &mut messages[mi].content[bi] {
                ContentBlock::Text { cache_control, .. }
                | ContentBlock::ToolResult { cache_control, .. } => {
                    *cache_control = Some(CacheControl::ephemeral());
                    return Some((mi, bi));
                }
                _ => {}
            }
        }
    }
    None
}

fn order_tools(mut tools: Vec<ToolDescriptor>) -> Vec<ToolDescriptor> {
    tools.sort_by(|a, b| (a.defer_loading, &a.name).cmp(&(b.defer_loading, &b.name)));
    tools
}

pub fn assemble(input: &PromptInput<'_>) -> AssembledPrompt {
    let mut system = vec![SystemBlock::cached(stable_system_text(
        input.bundle,
        input.static_instructions,
    ))];
    if let Some(v) = input.volatile_context.filter(|v| !v.is_empty()) {
        system.push(SystemBlock::plain(v));
    }

    let tools = order_tools(input.tools.clone());
    let catalog = serde_json::to_string(&tools).unwrap_or_default();
    let digest: String = Sha256::digest(catalog.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let tool_bp = ToolCatalogBreakpoint {
        tool_count: tools.len(),
        last_tool: tools.last().map(|t| t.name.clone()),
        digest,
        cache_control: (!tools.is_empty()).then(CacheControl::ephemeral),
    };

    let mut messages = input.messages.to_vec();
    clear_cache_marks(&mut messages);
    let stable_len = messages.len().saturating_sub(input.volatile_suffix);
    let conversation = mark_checkpoint(&mut messages, stable_len);

    let system_tokens = estimate_tokens(&[Message::user_text(
        system
            .iter()
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    )]);
    let tool_tokens = catalog.len().div_ceil(4);
    let used = system_tokens + tool_tokens + estimate_tokens(&messages);

    AssembledPrompt {
        system,
        tools,
        messages,
        breakpoints: CacheBreakpoints {
            system_block: 0,
            tools: tool_bp,
            conversation,
        },
        budget: input.budget.assess(used),
    }
}
