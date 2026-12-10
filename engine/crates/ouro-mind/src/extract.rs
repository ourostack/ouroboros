//! Deterministic span analysis: transcript rendering, reference extraction, truncation.

use ouro_core::{CompactionKind, ContentBlock, Message, Role};
use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

const MAX_LISTED: usize = 40;

fn regex(cell: &'static OnceLock<Option<Regex>>, pattern: &str) -> Option<&'static Regex> {
    cell.get_or_init(|| Regex::new(pattern).ok()).as_ref()
}

fn path_regexes() -> [Option<&'static Regex>; 2] {
    static DIR_PATH: OnceLock<Option<Regex>> = OnceLock::new();
    static BARE_FILE: OnceLock<Option<Regex>> = OnceLock::new();
    [
        regex(
            &DIR_PATH,
            r"(?:[A-Za-z]:[\\/]|~/|\.{1,2}/|/)?(?:[\w.@+-]+[\\/])+[\w.@+-]*\.[A-Za-z0-9]{1,8}",
        ),
        regex(
            &BARE_FILE,
            r"\b[\w-]+\.(?:rs|toml|json|jsonl|md|py|yaml|yml|txt|sh|ts|tsx|go)\b",
        ),
    ]
}

/// File paths mentioned in `text`, URLs excluded.
pub fn extract_paths(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for re in path_regexes().into_iter().flatten() {
        for m in re.find_iter(text) {
            let prev = text[..m.start()].chars().next_back();
            if prev.is_some_and(|c| {
                c.is_alphanumeric() || matches!(c, ':' | '/' | '\\' | '_' | '-' | '.')
            }) {
                continue;
            }
            let p = m.as_str().trim_end_matches('.');
            if !p.starts_with("state/sessions/") {
                out.insert(p.to_string());
            }
        }
    }
    out
}

/// Obligation ids such as `obl-1234` or `obligation_ab12`.
pub fn extract_obligation_ids(text: &str) -> BTreeSet<String> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    regex(&RE, r"(?i)\bobl(?:igation)?[-_][A-Za-z0-9][A-Za-z0-9_-]*")
        .map(|re| {
            re.find_iter(text)
                .map(|m| m.as_str().trim_end_matches(['-', '_']).to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn extract_timestamps(text: &str, out: &mut BTreeSet<String>) {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    if let Some(re) = regex(
        &RE,
        r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})?",
    ) {
        out.extend(re.find_iter(text).map(|m| m.as_str().to_string()));
    }
}

fn collect_strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|x| collect_strings(x, out)),
        Value::Object(m) => m.values().for_each(|x| collect_strings(x, out)),
        _ => {}
    }
}

/// Every text the span carries, tool-call input leaves included (so Windows paths are not
/// JSON-escaped when scanned).
fn message_texts(m: &Message) -> Vec<String> {
    let mut out = Vec::new();
    for b in &m.content {
        match b {
            ContentBlock::Text { text, .. } | ContentBlock::CompactionSummary { text, .. } => {
                out.push(text.clone());
            }
            ContentBlock::ToolUse { input, .. } => collect_strings(input, &mut out),
            ContentBlock::ToolResult { content, .. } => out.push(content.clone()),
            _ => {}
        }
    }
    out
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpanFacts {
    pub message_count: usize,
    pub tools: BTreeMap<String, usize>,
    pub files: BTreeSet<String>,
    pub obligations: BTreeSet<String>,
    pub first_timestamp: Option<String>,
    pub last_timestamp: Option<String>,
}

pub fn span_facts(messages: &[Message]) -> SpanFacts {
    let mut facts = SpanFacts {
        message_count: messages.len(),
        ..SpanFacts::default()
    };
    let mut stamps = BTreeSet::new();
    for m in messages {
        for b in &m.content {
            if let ContentBlock::ToolUse { name, .. } = b {
                *facts.tools.entry(name.clone()).or_default() += 1;
            }
        }
        for t in message_texts(m) {
            facts.files.extend(extract_paths(&t));
            facts.obligations.extend(extract_obligation_ids(&t));
            extract_timestamps(&t, &mut stamps);
        }
    }
    facts.first_timestamp = stamps.first().cloned();
    facts.last_timestamp = stamps.last().cloned();
    facts
}

pub(crate) fn capped_list<I: IntoIterator<Item = String>>(items: I) -> String {
    let items: Vec<String> = items.into_iter().collect();
    if items.is_empty() {
        return "none".into();
    }
    let extra = items.len().saturating_sub(MAX_LISTED);
    let mut s = items
        .into_iter()
        .take(MAX_LISTED)
        .collect::<Vec<_>>()
        .join(", ");
    if extra > 0 {
        s.push_str(&format!(" (+{extra} more)"));
    }
    s
}

/// Text of the deterministic non-LLM summary block.
pub fn mechanical_summary_text(facts: &SpanFacts, pointer: &str) -> String {
    let time = match (&facts.first_timestamp, &facts.last_timestamp) {
        (Some(a), Some(b)) => format!("{a} .. {b}"),
        _ => "unavailable".into(),
    };
    format!(
        "[MECHANICAL COMPACTION SUMMARY: no model wrote this]\n\
         Messages replaced: {}\n\
         Time range: {time}\n\
         Tools used: {}\n\
         Files mentioned: {}\n\
         Obligation ids mentioned: {}\n\
         Raw transcript: {pointer}\n\
         The next successful compaction replaces this block with an LLM summary.",
        facts.message_count,
        capped_list(facts.tools.iter().map(|(n, c)| format!("{n} x{c}"))),
        capped_list(facts.files.iter().cloned()),
        capped_list(facts.obligations.iter().cloned()),
    )
}

fn summarize_media_block(handle: &str, mime_type: &str, alt_text: Option<&str>) -> String {
    if let Some(rest) = handle.strip_prefix("data:") {
        let approx_bytes = rest
            .split_once(',')
            .map(|(_, data)| (data.trim_end_matches('=').len() * 3) / 4)
            .unwrap_or(0);
        match alt_text.map(str::trim).filter(|s| !s.is_empty()) {
            Some(alt) => format!("media [inline {mime_type}, ~{approx_bytes} bytes, alt: {alt}]"),
            None => format!("media [inline {mime_type}, ~{approx_bytes} bytes]"),
        }
    } else {
        format!("media {handle} ({mime_type})")
    }
}

/// Plain-text rendering of a span, so a summary request is valid however the span was cut.
pub fn render_span(messages: &[Message]) -> String {
    let mut out = String::new();
    for m in messages {
        let role = match m.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        out.push_str(&format!("[{role}]\n"));
        for b in &m.content {
            match b {
                ContentBlock::Text { text, .. } => out.push_str(text),
                ContentBlock::ToolUse { id, name, input } => {
                    out.push_str(&format!("tool_use {name} (id {id}): {input}"));
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    media,
                    ..
                } => {
                    let err = if *is_error { " ERROR" } else { "" };
                    out.push_str(&format!("tool_result{err} (id {tool_use_id}): {content}"));
                    for mb in media {
                        if let ContentBlock::Media {
                            handle,
                            mime_type,
                            alt_text,
                        } = mb
                        {
                            out.push('\n');
                            out.push_str(&summarize_media_block(
                                handle,
                                mime_type,
                                alt_text.as_deref(),
                            ));
                        }
                    }
                }
                ContentBlock::CompactionSummary { kind, text, .. } => {
                    let k = match kind {
                        CompactionKind::Llm => "llm",
                        CompactionKind::Mechanical => "mechanical",
                    };
                    out.push_str(&format!("earlier {k} compaction summary: {text}"));
                }
                ContentBlock::Media {
                    handle,
                    mime_type,
                    alt_text,
                } => {
                    out.push_str(&summarize_media_block(
                        handle,
                        mime_type,
                        alt_text.as_deref(),
                    ));
                }
                ContentBlock::ToolReference { tool_name } => {
                    out.push_str(&format!("tool reference {tool_name}"));
                }
                ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } => continue,
            }
            out.push('\n');
        }
        out.push('\n');
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Truncated {
    pub text: String,
    pub original_bytes: usize,
    pub original_lines: usize,
    pub kept_bytes: usize,
}

/// Slack above `cap` before an output counts as oversized, so a marker never re-triggers truncation.
pub const TRUNCATION_SLACK: usize = 512;

/// Keeps the head and tail of an oversized output and says exactly what was cut.
pub fn truncate_output(content: &str, cap: usize, pointer: &str) -> Option<Truncated> {
    if content.len() <= cap.saturating_add(TRUNCATION_SLACK) {
        return None;
    }
    let mut head = cap * 2 / 3;
    while !content.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail_start = content.len() - cap / 3;
    while !content.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let omitted = &content[head..tail_start];
    let original_lines = content.lines().count();
    let marker = format!(
        "\n[... truncated {} bytes and {} lines of a {}-byte, {original_lines}-line output; full output preserved at {pointer} ...]\n",
        omitted.len(),
        omitted.matches('\n').count(),
        content.len(),
    );
    let text = format!("{}{marker}{}", &content[..head], &content[tail_start..]);
    Some(Truncated {
        kept_bytes: head + (content.len() - tail_start),
        text,
        original_bytes: content.len(),
        original_lines,
    })
}
