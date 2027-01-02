//! Context trimming, Ari's design (docs/design/context.md): when a session is over
//! `context.maxTokens`, what old tool calls returned leaves first, oldest first, and then the
//! oldest messages, until the chat is `context.contextMargin` percent under its room
//! ([`ContextBudget`]). Nothing is ever summarized. Agents keep what matters by writing it down
//! as they go.

use crate::budget::ContextBudget;
use ouro_core::message::media_note;
use ouro_core::outside::unmarked;
use ouro_core::{ContentBlock, Message, Role, ToolDescriptor, estimate_tokens};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// Saved session history names each image by a `session-media:<sha256 hex>` handle for a
/// checked file under `state/session-media/`, so no base64 is written to `state/sessions/`.
pub const SESSION_MEDIA_SCHEME: &str = "session-media:";
/// What context estimates count for one inline image; a saved handle stands in for one.
const INLINE_MEDIA_ESTIMATE_BYTES: usize = 6_400;

/// Where the saved image `digest` is.
pub fn session_media_path(bundle_root: &Path, digest: &str) -> PathBuf {
    bundle_root.join("state").join("session-media").join(digest)
}

/// The tokens context estimates miss for saved image handles: core counts an inline image as
/// [`INLINE_MEDIA_ESTIMATE_BYTES`] but a handle as a short URL, and each is sent inline.
pub fn session_media_estimate_gap(history: &[Message]) -> usize {
    history
        .iter()
        .flat_map(Message::media_handles)
        .filter(|handle| handle.starts_with(SESSION_MEDIA_SCHEME))
        .map(|handle| INLINE_MEDIA_ESTIMATE_BYTES.saturating_sub(handle.len() + 256))
        .sum::<usize>()
        .div_ceil(4)
}

/// About how many tokens each of `messages` takes in a request that carries them: a message kept
/// only for the record, marked removed, takes none.
fn sent_size(message: &Message) -> usize {
    if message.removed.is_some() {
        return 0;
    }
    let one = std::slice::from_ref(message);
    estimate_tokens(one) + session_media_estimate_gap(one)
}

/// About how many tokens `messages` take in a request that carries them.
pub fn estimate_sent_tokens(messages: &[Message]) -> usize {
    messages.iter().map(sent_size).sum()
}

#[derive(Clone, Default)]
struct SchemaCost {
    outputs: HashMap<usize, usize>,
    call: usize,
    /// A later old result can outlive this call if replacing it saves nothing yet.
    shared: Vec<(usize, usize, usize)>,
}

impl SchemaCost {
    fn tokens(&self) -> usize {
        self.call + self.outputs.values().sum::<usize>()
    }
}

/// A portable request repeats the schema at each search result. A native request
/// can still need one copy after all the results leave, until the last call goes.
/// Budget for either wire without charging twice for a search followed by a call.
fn schema_costs(sent: &[Message], tools: &[ToolDescriptor], keep_from: usize) -> Vec<SchemaCost> {
    let mut costs = vec![SchemaCost::default(); sent.len()];
    if !tools.iter().any(|tool| tool.defer_loading) {
        return costs;
    }
    let mut calls = HashMap::new();
    let mut references = HashMap::<String, Vec<(usize, usize)>>::new();
    // The wire pairs results and rewrites duplicate IDs. Orphan results are
    // plain text, so their saved references load nothing.
    let mut original = HashMap::new();
    let replay = ouro_core::turn::replay_searches(sent, tools);
    for (source, message) in ouro_core::message::sendable_with_sources(&replay) {
        let Some(at) = source else { continue };
        let mut ids = sent[at].tool_uses().into_iter();
        // The wire keeps paired results in order, converting orphans to text.
        // Consume error results too: a sibling can reuse the same stored id.
        let mut results = sent[at]
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                _ => None,
            })
            .enumerate();
        for block in message.content {
            match block {
                ContentBlock::ToolUse { id, name, .. } => {
                    if let Some((stored, ..)) = ids.next() {
                        original.insert(id, stored);
                    }
                    calls.insert(name, at);
                }
                ContentBlock::ToolReference { tool_name } => {
                    calls.insert(tool_name, at);
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    media,
                    is_error,
                    ..
                } => {
                    let Some(&stored) = original.get(&tool_use_id) else {
                        continue;
                    };
                    let Some((result, _)) = results.find(|(_, id)| *id == stored) else {
                        continue;
                    };
                    if is_error {
                        continue;
                    }
                    for part in media {
                        if let ContentBlock::ToolReference { tool_name } = part {
                            references.entry(tool_name).or_default().push((at, result));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    for tool in tools.iter().filter(|tool| tool.defer_loading) {
        let call = calls.get(tool.name.as_str());
        let mut results = references.remove(tool.name.as_str()).unwrap_or_default();
        if call.is_none() && results.is_empty() {
            continue;
        }
        let schema = tool.input_schema.to_string().len().div_ceil(4);
        // Protected references outlive older calls. Otherwise the call needs
        // the last copy even if the output pass removes every reference.
        if let Some(&at) = call {
            costs[at].call += tool.description.len().div_ceil(4);
            if at >= keep_from || results.last().is_none_or(|(i, _)| *i < keep_from) {
                costs[at].call += schema;
                if let Some((later, result)) = results.pop()
                    && later > at
                    && later < keep_from
                {
                    costs[at].shared.push((later, result, schema));
                }
            }
        }
        for (at, result) in results {
            *costs[at].outputs.entry(result).or_default() += schema;
        }
    }
    costs
}

pub fn replayed_schema_tokens(sent: &[Message], tools: &[ToolDescriptor]) -> usize {
    if !tools.iter().any(|tool| tool.defer_loading) {
        return 0;
    }
    schema_costs(sent, tools, sent.len())
        .iter()
        .map(SchemaCost::tokens)
        .sum()
}

/// What stands in a call's result once its output has left. The agent decides whether the call
/// is safe to repeat: only it knows what the call did.
pub const OUTPUT_LEFT: &str = "[This output left the chat to make room. To see it again, repeat \
the call if it only reads. If it changed or sent something, don't repeat it: look at what it \
changed.]";

/// The tool whose results stay: they say where the agent's own words went, and who heard them.
const SENDS: &str = "send_message";

/// What a trim does: see [`trim_report`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrimReport {
    pub target_tokens: usize,
    pub measured_tokens: usize,
    pub messages_before: usize,
    pub messages_dropped: usize,
    /// How many tool results lose their output ([`drop_tool_outputs`]).
    pub outputs_dropped: usize,
    /// One past the last message whose tool results do, counted before any message goes.
    pub outputs_before: usize,
    /// The particular results that free space in the request this caller sees.
    pub outputs: OutputCuts,
}

/// Message and result ordinal. Thinking and other non-result blocks can be
/// absent from the request, and even siblings can have the same stored id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutputCuts(BTreeSet<(usize, usize)>);

impl OutputCuts {
    pub fn extend(&mut self, next: Self, offset: usize) {
        self.0
            .extend(next.0.into_iter().map(|(at, result)| (at + offset, result)));
    }

    pub fn apply(&self, messages: &mut [Message], offset: usize, bundle_root: &Path) {
        for &(at, result) in &self.0 {
            let Some(message) = at.checked_sub(offset).and_then(|i| messages.get_mut(i)) else {
                continue;
            };
            let mut results = message.content.iter_mut().filter_map(|block| match block {
                ContentBlock::ToolResult { content, media, .. } => Some((content, media)),
                _ => None,
            });
            if let Some((content, media)) = results.nth(result)
                && !content.starts_with(OUTPUT_LEFT)
            {
                *content = what_is_left(content, media, bundle_root);
                media.clear();
            }
        }
    }
}

impl TrimReport {
    pub fn trimmed(&self) -> bool {
        self.messages_dropped > 0 || self.outputs_dropped > 0
    }

    fn drop_output(&mut self, at: usize, result: usize) {
        self.outputs.0.insert((at, result));
        self.outputs_dropped = self.outputs.0.len();
        self.outputs_before = self.outputs_before.max(at + 1);
    }
}

/// Trims `messages` as [`trim_report`] says. An image that leaves is named by its path in the
/// bundle.
pub fn trim_messages(
    messages: &mut Vec<Message>,
    budget: &ContextBudget,
    measured_tokens: usize,
    keep_from: usize,
) -> TrimReport {
    let report = trim_report(
        messages,
        messages,
        budget,
        measured_tokens,
        keep_from,
        keep_from,
    );
    report.outputs.apply(messages, 0, Path::new(""));
    messages.drain(..report.messages_dropped);
    report
}

/// What has to leave `messages` once `measured_tokens`, a whole request, is past
/// [`ContextBudget::trims_past`], to bring it to [`ContextBudget::target_tokens`]. Messages from
/// `keep_from` on (the current turn) stay, and count as part of what is fixed. `sent` is what a
/// request carries of `messages`, each in its place, and any new message after them: what it leaves
/// out makes no room when it goes. Everything that goes counts as its estimated share of what the chat measures.
///
/// The output of old tool calls goes first, oldest first. If that isn't enough, the oldest
/// tool-coherent blocks go. A block is an assistant message with tool calls and the tool results
/// after it, or any other single message, so the history left never opens with a tool result. It
/// may open with the agent's own message, which providers take (the live contract check sends
/// them that shape, `starts_with_a_tool_call`).
///
/// If even that isn't enough, output the current turn got before `own_before` goes, oldest first: a
/// long turn may have filled the window itself. Its messages stay.
pub fn trim_report(
    messages: &[Message],
    sent: &[Message],
    budget: &ContextBudget,
    measured_tokens: usize,
    keep_from: usize,
    own_before: usize,
) -> TrimReport {
    trim_report_with_tools(
        messages,
        sent,
        budget,
        measured_tokens,
        keep_from,
        own_before,
        &[],
    )
}

/// As [`trim_report`], counting deferred schemas where the chat brings them back.
pub fn trim_report_with_tools(
    messages: &[Message],
    sent: &[Message],
    budget: &ContextBudget,
    measured_tokens: usize,
    keep_from: usize,
    own_before: usize,
    tools: &[ToolDescriptor],
) -> TrimReport {
    let mut report = TrimReport {
        target_tokens: budget.target_tokens(),
        measured_tokens,
        messages_before: messages.len(),
        ..TrimReport::default()
    };
    if measured_tokens <= budget.trims_past() || messages.is_empty() {
        return report;
    }
    let keep_from = keep_from.min(messages.len()).min(sent.len());
    let own_before = own_before.clamp(keep_from, sent.len());
    let mut remaining = measured_tokens as f64;

    let mut schemas = schema_costs(sent, tools, keep_from);
    let size = |at: usize| sent_size(&sent[at]) + schemas[at].tokens();
    let estimated = (0..sent.len()).map(size).sum::<usize>();
    // The fixed part stays whatever leaves, so nothing that leaves is credited with any of it.
    let fixed = budget.fixed_tokens as f64;
    let share = (remaining - fixed).max(0.0) / estimated.max(1) as f64;
    // What a message still takes once its output has left.
    let size_left = |at: usize, schema: &SchemaCost| {
        let size = sent_size(&sent[at]) + schema.tokens();
        let freed = old_outputs(sent, at, schema)
            .iter()
            .map(|(_, tokens)| tokens)
            .sum();
        size.saturating_sub(freed)
    };
    // What of the current turn has to stay is as fixed as the instructions are. Older messages
    // share the room beside it, or one long message would push out all of them.
    // Its earlier output only counts as staying while all of the turn fits.
    let with_turn = |own: usize| budget.fixed_tokens + (share * own as f64) as usize;
    let whole = with_turn((keep_from..sent.len()).map(size).sum());
    let beside = budget.clone().with_fixed(if whole < budget.trims_past() {
        whole
    } else {
        let own = (keep_from..own_before)
            .map(|at| size_left(at, &schemas[at]))
            .sum::<usize>();
        with_turn(own + (own_before..sent.len()).map(size).sum::<usize>())
    });
    let target = beside.target_tokens();
    report.target_tokens = target;
    let take_outputs = |range: std::ops::Range<usize>,
                        schemas: &[SchemaCost],
                        remaining: &mut f64,
                        report: &mut TrimReport| {
        for at in range {
            if *remaining <= target as f64 {
                return;
            }
            if sent[at].removed.is_some() {
                continue;
            }
            for (result, freed) in old_outputs(sent, at, &schemas[at]) {
                *remaining -= share * freed as f64;
                report.drop_output(at, result);
                if *remaining <= target as f64 {
                    return;
                }
            }
        }
    };
    take_outputs(0..keep_from, &schemas, &mut remaining, &mut report);
    if remaining <= target as f64 {
        return report;
    }

    // Removing a call can make a later short reference worth trimming for
    // the first time. Give it that chance before losing more conversation.
    let mut cut = 0;
    while cut < keep_from && remaining > target as f64 {
        let end = block_end(messages, cut).min(keep_from);
        remaining -= share
            * (cut..end)
                .map(|at| size_left(at, &schemas[at]))
                .sum::<usize>() as f64;
        let (past, kept) = schemas.split_at_mut(end);
        let mut reconsider = BTreeSet::new();
        for &(later, result, tokens) in past[cut..].iter().flat_map(|cost| &cost.shared) {
            if later < end || report.outputs.0.contains(&(later, result)) {
                continue;
            }
            remaining += share * tokens as f64;
            *kept[later - end].outputs.entry(result).or_default() += tokens;
            reconsider.insert((later, result));
        }
        for (later, result) in reconsider {
            if remaining <= target as f64 {
                break;
            }
            if let Some((_, freed)) = old_outputs(sent, later, &kept[later - end])
                .into_iter()
                .find(|(ordinal, _)| *ordinal == result)
            {
                remaining -= share * freed as f64;
                report.drop_output(later, result);
            }
        }
        cut = end;
    }
    report.messages_dropped = cut;

    take_outputs(keep_from..own_before, &schemas, &mut remaining, &mut report);
    report
}

/// Puts [`OUTPUT_LEFT`] in place of what the tool calls in `messages[..before]` returned, with
/// the path of anything saved of it and the id of any job it is about. Each call stays and keeps
/// its result, since providers refuse a call without one. Doing it again changes nothing.
pub fn drop_tool_outputs(messages: &mut [Message], before: usize, bundle_root: &Path) {
    let mut cuts = OutputCuts::default();
    for at in 0..before.min(messages.len()) {
        for (result, _) in old_outputs(messages, at, &SchemaCost::default()) {
            cuts.0.insert((at, result));
        }
    }
    cuts.apply(messages, 0, bundle_root);
}

/// Outputs worth dropping, including short results that load schemas. The schema
/// cost is accounted for separately because a later call may still need it.
fn old_outputs(messages: &[Message], at: usize, schemas: &SchemaCost) -> Vec<(usize, usize)> {
    let mut occurrences = HashMap::new();
    messages[at]
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                media,
                ..
            } => Some((tool_use_id, content, media)),
            _ => None,
        })
        .enumerate()
        .filter_map(|(result, (id, content, media))| {
            let occurrence = occurrences.entry(id).or_insert(0);
            let send = is_send(&messages[..at], id, *occurrence);
            *occurrence += 1;
            if send || content.starts_with(OUTPUT_LEFT) {
                return None;
            }
            let images = media
                .iter()
                .filter(|b| matches!(b, ContentBlock::Media { .. }))
                .count();
            let schema = schemas.outputs.get(&result).copied().unwrap_or_default();
            let bytes = content.len() + images * INLINE_MEDIA_ESTIMATE_BYTES + schema * 4;
            let freed = bytes.saturating_sub(OUTPUT_LEFT.len()) / 4;
            (freed > 0).then_some((result, freed))
        })
        .collect()
}

/// Repeated ids pair in order within the latest step.
fn is_send(before: &[Message], id: &str, occurrence: usize) -> bool {
    before
        .iter()
        .rev()
        .flat_map(Message::tool_uses_in_execution_order)
        .filter(|(call, ..)| *call == id)
        .nth(occurrence)
        .is_some_and(|(_, name, _)| name == SENDS)
}

/// The note for an output that leaves: how to get it back, the paths of what was saved, and the
/// ids that a job or a watch can only be reached by.
fn what_is_left(content: &str, media: &[ContentBlock], bundle_root: &Path) -> String {
    let mut note = OUTPUT_LEFT.to_string();
    let from = content
        .strip_prefix("<outside from=\"")
        .and_then(|rest| rest.split_once("\">\n"))
        .map(|(from, _)| from);
    let named = [
        // A shell call too long to show whole names the file that has all of it.
        ("full_output", "All of it is saved in"),
        ("job_id", "Its job_id is"),
        ("watch_id", "Its watch_id is"),
    ];
    if named.iter().any(|(key, _)| content.contains(key))
        && let Ok(output) = serde_json::from_str::<serde_json::Value>(unmarked(content))
    {
        for (key, says) in named {
            if let Some(value) = output[key].as_str() {
                let value = match from {
                    Some(from) => ouro_core::outside::mark_inline(from, value),
                    None => value.to_string(),
                };
                note += &format!(" {says} `{value}`.");
            }
        }
    }
    for block in media {
        if let ContentBlock::Media {
            handle,
            mime_type,
            alt_text,
        } = block
            && let Some(digest) = handle.strip_prefix(SESSION_MEDIA_SCHEME)
        {
            let path = session_media_path(bundle_root, digest);
            let why = format!("see it again with view_image `{}`", path.display());
            if let ContentBlock::Text { text, .. } =
                media_note(mime_type, alt_text.as_deref(), &why)
            {
                note += &format!(" {text}");
            }
        }
    }
    note
}

/// One past the last message of the block that starts at `start`.
fn block_end(messages: &[Message], start: usize) -> usize {
    let calls_tools = messages[start].role == Role::Assistant
        && messages[start]
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
    let mut end = start + 1;
    if calls_tools {
        while end < messages.len() && is_tool_result(&messages[end]) {
            end += 1;
        }
    }
    end
}

fn is_tool_result(m: &Message) -> bool {
    m.role == Role::User
        && m.content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
}
