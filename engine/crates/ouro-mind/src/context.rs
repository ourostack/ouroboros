//! Context trimming, Ari's design (docs/design/context.md): when a session is over
//! `context.maxTokens`, what old tool calls returned leaves first, oldest first, and then the
//! oldest messages, until the chat is `context.contextMargin` percent under its room
//! ([`ContextBudget`]). Nothing is ever summarized. Agents keep what matters by writing it down
//! as they go.

use crate::budget::ContextBudget;
use ouro_core::message::media_note;
use ouro_core::outside::unmarked;
use ouro_core::{ContentBlock, Message, Role, estimate_tokens};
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
}

impl TrimReport {
    pub fn trimmed(&self) -> bool {
        self.messages_dropped > 0 || self.outputs_dropped > 0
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
    drop_tool_outputs(messages, report.outputs_before, Path::new(""));
    messages.drain(..report.messages_dropped);
    report
}

/// What has to leave `messages` once `measured_tokens`, a whole request, is past
/// [`ContextBudget::trims_past`], to bring it to [`ContextBudget::target_tokens`]. Messages from
/// `keep_from` on (the current turn) stay whole, and count as part of what is fixed. `sent` is what a request carries of `messages`,
/// each in its place, and any new message after them: what it leaves out makes no room when it
/// goes. Everything that goes counts as its estimated share of what the chat measures.
///
/// The output of old tool calls goes first, oldest first. If that isn't enough, the oldest
/// tool-coherent blocks go. A block is an assistant message with tool calls and the tool results
/// after it, or any other single message, so the history left never opens with a tool result. It
/// may open with the agent's own message, which providers take (the live contract check sends
/// them that shape, `starts_with_a_tool_call`).
///
/// If even that isn't enough, output the current turn got before `own_before` goes: a turn that
/// goes on after a restart or an approval may have filled the window itself. Its messages stay.
pub fn trim_report(
    messages: &[Message],
    sent: &[Message],
    budget: &ContextBudget,
    measured_tokens: usize,
    keep_from: usize,
    own_before: usize,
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

    let estimated = estimate_sent_tokens(sent);
    // The fixed part stays whatever leaves, so nothing that leaves is credited with any of it.
    let fixed = budget.fixed_tokens as f64;
    let share = (remaining - fixed).max(0.0) / estimated.max(1) as f64;
    let outputs_size = |at: usize| -> usize {
        let outputs = old_outputs(sent, at);
        outputs.iter().map(|(_, tokens)| tokens).sum()
    };
    // What a message still takes once its output has left.
    let size_left = |at: usize| match sent_size(&sent[at]) {
        0 => 0,
        size => size.saturating_sub(outputs_size(at)),
    };
    // What of the current turn has to stay is as fixed as the instructions are. Older messages
    // share the room beside it, or one long message would push out all of them.
    // Its earlier output only counts as staying while all of the turn fits.
    let with_turn = |own: usize| budget.fixed_tokens + (share * own as f64) as usize;
    let whole = with_turn(estimate_sent_tokens(&sent[keep_from..]));
    let beside = budget.clone().with_fixed(if whole < budget.trims_past() {
        whole
    } else {
        let own = (keep_from..own_before).map(size_left).sum::<usize>();
        with_turn(own + estimate_sent_tokens(&sent[own_before..]))
    });
    let target = beside.target_tokens();
    report.target_tokens = target;
    let take_outputs =
        |range: std::ops::Range<usize>, remaining: &mut f64, report: &mut TrimReport| {
            for at in range {
                if *remaining <= target as f64 {
                    return;
                }
                if sent[at].removed.is_some() {
                    continue;
                }
                let outputs = old_outputs(sent, at);
                if !outputs.is_empty() {
                    *remaining -= share * outputs_size(at) as f64;
                    report.outputs_dropped += outputs.len();
                    report.outputs_before = at + 1;
                }
            }
        };
    take_outputs(0..keep_from, &mut remaining, &mut report);
    if remaining <= target as f64 {
        return report;
    }

    // Every older output has left by now, so a message frees only the rest of itself.
    let mut cut = 0;
    while cut < keep_from && remaining > target as f64 {
        let end = block_end(messages, cut).min(keep_from);
        remaining -= share * (cut..end).map(size_left).sum::<usize>() as f64;
        cut = end;
    }
    report.messages_dropped = cut;

    take_outputs(keep_from..own_before, &mut remaining, &mut report);
    report
}

/// Puts [`OUTPUT_LEFT`] in place of what the tool calls in `messages[..before]` returned, with
/// the path of anything saved of it and the id of any job it is about. Each call stays and keeps
/// its result, since providers refuse a call without one. Doing it again changes nothing.
pub fn drop_tool_outputs(messages: &mut [Message], before: usize, bundle_root: &Path) {
    for at in 0..before.min(messages.len()) {
        for (block, _) in old_outputs(messages, at) {
            if let ContentBlock::ToolResult { content, media, .. } =
                &mut messages[at].content[block]
            {
                *content = what_is_left(content, media, bundle_root);
                media.clear();
            }
        }
    }
}

/// The tool results in `messages[at]` that are longer than the note that would replace them:
/// where each is in the message, and about how many tokens replacing it frees.
fn old_outputs(messages: &[Message], at: usize) -> Vec<(usize, usize)> {
    let results = messages[at].content.iter().enumerate();
    results
        .filter_map(|(i, block)| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                media,
                ..
            } if !content.starts_with(OUTPUT_LEFT) && !is_send(&messages[..at], tool_use_id) => {
                let images = media
                    .iter()
                    .filter(|b| matches!(b, ContentBlock::Media { .. }))
                    .count();
                let bytes = content.len() + images * INLINE_MEDIA_ESTIMATE_BYTES;
                let freed = bytes.saturating_sub(OUTPUT_LEFT.len()) / 4;
                (freed > 0).then_some((i, freed))
            }
            _ => None,
        })
        .collect()
}

/// Whether the call `id`, the latest of that id in `before`, sent a message.
fn is_send(before: &[Message], id: &str) -> bool {
    let mut calls = before.iter().rev().flat_map(Message::tool_uses);
    calls
        .find(|(call, ..)| *call == id)
        .is_some_and(|(_, name, _)| name == SENDS)
}

/// The note for an output that leaves: how to get it back, the paths of what was saved, and the
/// ids that a job or a watch can only be reached by.
fn what_is_left(content: &str, media: &[ContentBlock], bundle_root: &Path) -> String {
    let mut note = OUTPUT_LEFT.to_string();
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
