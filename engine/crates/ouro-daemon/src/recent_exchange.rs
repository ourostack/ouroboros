//! What was last said in a chat, as a few plain lines a prompt can carry.
//!
//! A turn that runs outside a chat but speaks into it (a scheduled task or a reminder) cannot see
//! that chat's history, so it can say again what the agent already said there. [`recent_exchange`]
//! reads the chat's stored session history without changing it and renders the last few messages
//! each way: who said it, when, and the trimmed text. Only plain text is shown: the harness's
//! `<turn_context>` blocks, tool calls, tool results, thinking and summaries are left out, and the
//! result goes through the secret redactor. It is orientation, not a gate: nothing is held back.

use crate::outbound_record::{TakenSends, hide_sessions};
use crate::resume::turn_key;
use crate::{Daemon, read_session_history, session_history_path};
use ouro_arc::ArcStore;
use ouro_core::cut::cut;
use ouro_core::turn::{
    CONTINUE_PROMPT, CUT_CALL_PROMPT, EXPIRED_TOOL_RESULT_PREFIX, GO_ON,
    HOOK_BLOCKED_TOOL_RESULT_PREFIX, INTERRUPTED_TOOL_RESULT_PREFIX, LET_GO,
    SKIPPED_TOOL_RESULT_PREFIX, THOUGHT_ONLY_PROMPT, WROTE_CALL_PROMPT,
};
use ouro_core::waiting::is_look;
use ouro_core::{ContentBlock, Message, Role, Trust};
use ouro_mind::prompt::{neutralize_turn_context_tags, turn_context_of};
use ouro_sense_host::host::{HANDED_BACK, split_headings};
use ouro_sense_host::identity::GroupChat;
use ouro_sense_host::runner::{ReplyTo, is_silent_reply};
use std::borrow::Cow;
use std::path::Path;

/// How many of the latest messages the person (or people) sent are shown.
pub const RECENT_INBOUND: usize = 3;
/// How many of the latest messages the agent sent are shown.
pub const RECENT_OUTBOUND: usize = 3;
/// The most characters of one message that are shown; longer ones are cut and end in `…`.
pub const RECENT_TEXT_CHARS: usize = 280;

/// How the agent gets a link another session sees without its key.
pub(crate) const WHOLE_LINK: &str = "Where a link reads [REDACTED:link-key], its key lets anyone \
    in; `ouro-v2 sessions --message <id>` prints that message whole. In a turn without `shell`, \
    `hand_off` has a job run it and tell you.";

/// [`WHOLE_LINK`] for a list that holds more than messages.
pub const WHOLE_LINK_IN_RECORD: &str = "Where a link reads [REDACTED:link-key], its key \
    lets anyone in. To read it whole: for a message, run `ouro-v2 sessions --message <id>`, or \
    `hand_off` has a job run it if this turn has no `shell`; for a promise, run \
    `ouro-v2 obligations --show <id>` the same way; for a scheduled task, \
    `list_scheduled_tasks` with its `id`; for anything else, find the message it came from with \
    `peek_session`.";

/// `records` as a session that didn't write them reads them: the keys in links are hidden, and
/// when one is, `hidden` says how to read it whole.
pub fn records_elsewhere(records: &serde_json::Value) -> serde_json::Value {
    let mut shown = ouro_core::redact::hide_link_keys_in(records);
    if shown != *records {
        shown["hidden"] = serde_json::json!(WHOLE_LINK_IN_RECORD);
    }
    shown
}

/// A one-to-one chat is a conversation when each side said at least this much within
/// [`LIVE_WINDOW_MS`]; fewer is a question and its answer.
const LIVE_EACH: usize = 3;
const LIVE_WINDOW_MS: u64 = 60 * 60 * 1000;

/// One message in the chat, in the order it was said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Said {
    pub(crate) from_agent: bool,
    has_send_header: bool,
    pub(crate) who: String,
    pub(crate) at_ms: Option<u64>,
    message_id: Option<String>,
    inbound_key: Option<String>,
    pub(crate) text: String,
}

/// The recent exchange in the chat whose turns run in `session` (`{sense}:{conversation_id}`),
/// rendered at `now_ms` and redacted. History that can't be read is said in one line.
/// `viewer` is whose turn reads it: a guest's is given only what [`heard_by`] lets it hear.
pub fn recent_exchange(daemon: &Daemon, session: &str, viewer: Trust, now_ms: u64) -> String {
    exchange(
        daemon,
        session,
        room_in(session).as_ref(),
        viewer,
        now_ms,
        str::to_string,
    )
}

/// [`recent_exchange`] for a turn that runs outside the chat: the keys in its links are hidden.
pub fn recent_exchange_elsewhere(
    daemon: &Daemon,
    session: &str,
    viewer: Trust,
    now_ms: u64,
) -> String {
    exchange_elsewhere(daemon, session, room_in(session).as_ref(), viewer, now_ms)
}

/// A scheduled task knows whether `#` belongs to a native chat id or names a thread.
pub(crate) fn exchange_elsewhere(
    daemon: &Daemon,
    session: &str,
    room: Option<&ReplyTo>,
    viewer: Trust,
    now_ms: u64,
) -> String {
    let hide = ouro_core::redact::hide_link_keys;
    let mut text = exchange(daemon, session, room, viewer, now_ms, hide);
    if viewer >= Trust::Family && text.contains(ouro_core::redact::LINK_KEY) {
        text.push_str(&format!("\n{WHOLE_LINK} `peek_session` gives its id."));
    }
    text
}

fn exchange(
    daemon: &Daemon,
    session: &str,
    room: Option<&ReplyTo>,
    viewer: Trust,
    now_ms: u64,
    shown: fn(&str) -> String,
) -> String {
    let history = daemon
        .arc_store()
        .map_err(|e| e.to_string())
        .and_then(|arc| chat_history(&arc, daemon.bundle().root(), session));
    let text = match history {
        Ok(messages) => {
            let heard = heard_by(
                viewer,
                room,
                &messages,
                messages.len(),
                &TakenSends::of(&messages),
            );
            let mut heard = heard.to_vec();
            for block in heard.iter_mut().flat_map(|m| &mut m.content) {
                if let ContentBlock::Text { text, .. } = block {
                    *text = shown(text);
                }
            }
            render_recent_exchange(session, &heard, now_ms)
        }
        Err(error) => format!("Recent exchange in this chat ({session}): unreadable ({error})."),
    };
    daemon.redactor().redact(&text)
}

/// The tools turn `key` called in `session`, in order and redacted. `None` when its steps can't be
/// read.
pub(crate) fn calls_of(daemon: &Daemon, session: &str, key: &str) -> Option<Vec<String>> {
    let arc = daemon.arc_store().ok()?;
    let history = chat_history(&arc, daemon.bundle().root(), session).ok()?;
    let (start, _, end) = crate::resume::span(&history, key)?;
    let calls = history[start..end].iter().flat_map(Message::tool_uses);
    Some(
        calls
            .map(|(_, tool, input)| shown(daemon, tool, input))
            .collect(),
    )
}

fn shown(daemon: &Daemon, tool: &str, input: &serde_json::Value) -> String {
    let input = ouro_core::deed(tool, input).to_string();
    let call = daemon.redactor().redact(&format!("{tool} {input}"));
    cut(&call, tool.chars().count() + 1 + RECENT_TEXT_CHARS)
}

/// The chat `req` answers. An approval given from the CLI names none, but its session does.
pub(crate) fn room_of(req: &crate::TurnRequest) -> Option<ReplyTo> {
    req.reply_to.clone().or_else(|| room_in(&req.session))
}

/// The chat whose turns run in `session`.
fn room_in(session: &str) -> Option<ReplyTo> {
    let (sense, chat) = session.split_once(':')?;
    Some(ReplyTo {
        sense: sense.into(),
        conversation_id: if ouro_arc::split_thread(sense, chat).1.is_some() {
            session.into()
        } else {
            chat.into()
        },
        message_id: None,
        in_reply_to: None,
    })
}

/// The chat's stored history, read without changing anything: the SQLite copy when there is
/// one (a legacy copy is at worst a little behind), otherwise the on-disk mirror.
fn chat_history(arc: &ArcStore, bundle_root: &Path, session: &str) -> Result<Vec<Message>, String> {
    // A chat whose peer changed its key goes on from the one under the key before.
    let past = crate::past_sessions(bundle_root, session);
    for id in std::iter::once(session).chain(past.iter().map(String::as_str)) {
        let stored = arc.session_history_blob_with_generation(id);
        let mut messages: Vec<Message> = match stored.map_err(|e| e.to_string())? {
            Some(stored) => serde_json::from_str(&stored.body).map_err(|e| e.to_string())?,
            None => read_session_history(&session_history_path(bundle_root, id))?,
        };
        if !messages.is_empty() {
            crate::resume::hide_refused(arc, &mut messages).map_err(|e| e.to_string())?;
            return Ok(messages);
        }
    }
    Ok(Vec::new())
}

/// What was said in `room`, by `messages`: none of the agent's words that stayed out of the chat,
/// whoever is reading.
pub(crate) fn said_in(messages: &[Message], room: Option<&ReplyTo>) -> Vec<Said> {
    let sends = TakenSends::of(messages);
    let heard = heard_by(Trust::Stranger, room, messages, messages.len(), &sends);
    let mut said = plain_messages(&heard, None);
    for s in said.iter_mut().filter(|s| s.has_send_header) {
        if let Some((_, words)) = s.text.split_once("] ") {
            s.text = words.into();
        }
    }
    said
}

/// The last [`RECENT_INBOUND`] messages from others and [`RECENT_OUTBOUND`] from the agent in
/// `messages`, oldest first, each `- <when>, <who>: <text>`. Times come from each user turn's
/// `time_utc:` evidence; the agent's reply carries the time of the turn it answered. Each side's
/// latest are picked apart from the other's, so a line says where messages between them are left
/// out: without it, an answer seems to follow a question it never answered.
pub fn render_recent_exchange(session: &str, messages: &[Message], now_ms: u64) -> String {
    let said = plain_messages(messages, None);
    let keep = |from_agent: bool, n: usize| -> Vec<usize> {
        let mut idx: Vec<usize> = (0..said.len())
            .filter(|&i| said[i].from_agent == from_agent)
            .collect();
        // told: a line where they were says how many
        idx.drain(..idx.len().saturating_sub(n));
        idx
    };
    let mut shown = keep(false, RECENT_INBOUND);
    shown.extend(keep(true, RECENT_OUTBOUND));
    shown.sort_unstable();
    if shown.is_empty() {
        return format!(
            "Recent exchange in this chat ({session}): nothing has been said there yet."
        );
    }
    let mut out = format!("Recent exchange in this chat ({session}), oldest first:");
    let mut next = 0;
    for i in shown {
        let s = &said[i];
        match i - next {
            0 => {}
            1 => out.push_str("\n- (1 message not shown)"),
            n => out.push_str(&format!("\n- ({n} messages not shown)")),
        }
        next = i + 1;
        if s.has_send_header {
            out.push_str(&format!("\n- {}", one_line(&s.text)));
            continue;
        }
        let when = match s.at_ms {
            Some(at) => format!(
                "{} ago ({})",
                crate::nerves::sense_checks::age(now_ms.saturating_sub(at)),
                crate::format_utc_iso8601(at)
            ),
            None => "time not recorded".to_string(),
        };
        out.push_str(&format!("\n- {when}, {}: {}", s.who, one_line(&s.text)));
    }
    out
}

/// Every plain-text message in `messages`, in order, with who said it and when.
fn plain_messages(messages: &[Message], reply: Option<&ReplyTo>) -> Vec<Said> {
    let mut out = Vec::new();
    let mut turn_at: Option<u64> = None;
    let mut mid_reply = false;
    let sends = TakenSends::of(messages);
    for (index, m) in messages.iter().enumerate() {
        if m.removed.is_some() {
            continue;
        }
        let context = turn_context_of(m);
        // Another session's message to this chat, told to the turn that was running.
        let taken = m
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text, .. } if m.role == Role::User && sends.holds(text) => {
                    Some(text)
                }
                _ => None,
            })
            .map(|text| Said {
                from_agent: true,
                has_send_header: true,
                who: "you (sent on your own)".into(),
                at_ms: None,
                message_id: None,
                inbound_key: None,
                text: text.into(),
            });
        let skip = usize::from(context.is_some());
        if let Some(room) = reply
            && index > 0
            && m.role == Role::User
            && m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
        {
            for _ in crate::deliveries(&messages[index - 1..=index])
                .iter()
                .filter(|sent| sent.in_room(room))
            {
                out.push(Said {
                    from_agent: true,
                    has_send_header: false,
                    who: "you".into(),
                    at_ms: turn_at,
                    message_id: None,
                    inbound_key: None,
                    text: String::new(),
                });
            }
        }
        if m.content.iter().any(|b| {
            matches!(
                b,
                ContentBlock::ToolResult { .. } | ContentBlock::CompactionSummary { .. }
            )
        }) {
            out.extend(taken);
            continue;
        }
        let text: Vec<&str> = m
            .content
            .iter()
            .skip(skip)
            .filter_map(|b| match b {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .filter(|text| {
                mid_reply |= text.starts_with(CONTINUE_PROMPT);
                // A recorded send is the agent's own message, private line and all.
                m.proactive_outbound || !harness_wrote(text)
            })
            .collect();
        let mut words = text.join(" ");
        if let Some(steer) = ouro_core::waiting::after_unsent(&words) {
            // The text before it reached no one.
            out.pop();
            words = steer.trim().into();
        }
        out.extend(taken);
        match m.role {
            Role::User => {
                let evidence = context.map(evidence_of).unwrap_or_default();
                turn_at = evidence.0;
                let text = spoken(&words);
                if !text.trim().is_empty() {
                    out.push(Said {
                        from_agent: false,
                        has_send_header: false,
                        who: evidence.1.unwrap_or_else(|| "them".to_string()),
                        at_ms: turn_at,
                        message_id: evidence.2,
                        inbound_key: crate::resume::turn_key(m).map(str::to_string),
                        text: text.to_string(),
                    });
                }
            }
            Role::Assistant if !is_silent_reply(&words) => {
                // The output token limit cut one reply into several messages.
                if std::mem::take(&mut mid_reply)
                    && !m.proactive_outbound
                    && let Some(cut) = out
                        .last_mut()
                        .filter(|said| said.from_agent && !said.has_send_header)
                {
                    cut.text.push_str(&words);
                    continue;
                }
                let (who, at_ms) = if m.proactive_outbound {
                    // A proactive send never inherits the preceding turn's time.
                    ("you (sent on your own)".to_string(), None)
                } else {
                    ("you".to_string(), turn_at)
                };
                out.push(Said {
                    from_agent: true,
                    has_send_header: m.proactive_outbound
                        && words.starts_with(crate::outbound_record::SENT_PREFIX),
                    who,
                    at_ms,
                    message_id: None,
                    inbound_key: None,
                    text: words,
                });
            }
            _ => {}
        }
    }
    out
}

/// What was said in a saved chat, oldest first, as a turn of trust `viewer` may hear it: the
/// person's words and the agent's by turns, without what the harness or a tool wrote.
pub(crate) fn as_said(viewer: Trust, history: &[Message]) -> Vec<(Role, String)> {
    let sends = TakenSends::of(history);
    let heard = heard_by(viewer, None, history, history.len(), &sends);
    let mut said: Vec<(Role, String)> = Vec::new();
    // A send this chat was told about went out elsewhere or on its own, not as a reply here.
    for part in plain_messages(&heard, None)
        .into_iter()
        .filter(|part| !part.has_send_header)
    {
        let role = if part.from_agent {
            Role::Assistant
        } else {
            Role::User
        };
        match said.last_mut() {
            Some((last, text)) if *last == role => {
                text.push_str("\n\n");
                text.push_str(&part.text);
            }
            _ => said.push((role, part.text)),
        }
    }
    said
}

/// The highest trust a turn in `history` ran at, or a note left there came from. One whose trust
/// isn't on record counts as Family, and so does a history with no turn's opening. The newest
/// turn keeps its opening through every trim.
pub(crate) fn highest_trust(history: &[Message]) -> Trust {
    let turns = history.iter().filter_map(turn_context_of).map(trust_of);
    let Some(turns) = turns.map(|t| t.unwrap_or(Trust::Family)).max() else {
        return Trust::Family;
    };
    history
        .iter()
        .filter_map(|m| crate::outbound_record::note_trust(m.id.as_deref()?))
        .map(|t| t.unwrap_or(Trust::Family))
        .fold(turns, Trust::max)
}

/// The highest trust on record for a turn in `history`, or for a note left there.
pub(crate) fn recorded_trust(history: &[Message]) -> Option<Trust> {
    let turns = history.iter().filter_map(turn_context_of);
    let notes = history.iter().filter_map(|m| m.id.as_deref());
    let notes = notes.filter_map(crate::outbound_record::note_trust);
    turns.filter_map(trust_of).chain(notes.flatten()).max()
}

/// Where what came after the agent's last look starts, as a message of `history` and a block in it,
/// or the opening of the turn `after` when it never looked.
fn since_last_look(history: &[Message], after: &str) -> Option<(usize, usize)> {
    let looks = |b: &ContentBlock| matches!(b, ContentBlock::Text { text, .. } if is_look(text));
    let looked = history
        .iter()
        .enumerate()
        .rev()
        .find_map(|(at, m)| Some((at, m.content.iter().rposition(looks)? + 1)));
    looked.or_else(|| {
        let at = history.iter().position(|m| turn_key(m) == Some(after));
        at.map(|at| (at, 0))
    })
}

/// How the harness's own answer to a call it stopped starts: no fault of the tool.
const NOT_THE_TOOL: [&str; 5] = [
    SKIPPED_TOOL_RESULT_PREFIX,
    EXPIRED_TOOL_RESULT_PREFIX,
    INTERRUPTED_TOOL_RESULT_PREFIX,
    HOOK_BLOCKED_TOOL_RESULT_PREFIX,
    "denied",
];

/// Whether the agent used a tool since its last look, or from the turn `after` on, without a
/// `report_friction` after it: then the tools whose calls failed, with how often when that was
/// more than once.
pub(crate) fn unreported(history: &[Message], after: &str) -> Option<Vec<String>> {
    let (start, _) = since_last_look(history, after)?;
    let mut calls = Vec::new();
    for message in history[start..].iter().filter(|m| !m.proactive_outbound) {
        for (id, name, input) in message.tool_uses() {
            calls.push((id, name, input, None));
        }
        for block in &message.content {
            if let ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error: true,
                ..
            } = block
                // A later turn may use an id again.
                && let Some(call) = calls.iter_mut().rev().find(|c| c.0 == tool_use_id)
            {
                call.3 = Some(content.as_str());
            }
        }
    }
    let mut used = false;
    let mut failed: Vec<(&str, usize)> = Vec::new();
    for (_, name, input, error) in calls {
        if error.is_some_and(|e| NOT_THE_TOOL.iter().any(|start| e.starts_with(start))) {
            continue;
        }
        match name {
            // Without a component it only looks at a report, or takes one.
            "report_friction" => {
                let about = input["component"].as_str().unwrap_or_default();
                if error.is_none() && !about.trim().is_empty() {
                    used = false;
                    failed.clear();
                }
            }
            "rest" => {}
            _ if error.is_some() => match failed.iter_mut().find(|(n, _)| *n == name) {
                Some((_, times)) => *times += 1,
                None => failed.push((name, 1)),
            },
            "send_message" => {}
            _ => used = true,
        }
    }
    let told = failed.iter().map(|(name, times)| match times {
        1 => format!("`{name}`"),
        _ => format!("`{name}` ({times} times)"),
    });
    (used || !failed.is_empty()).then(|| told.collect())
}

/// What the person wrote in `history` since the agent last looked at it again
/// ([`ouro_core::waiting::look_again`]), or from the turn `after` on when it never has: each message
/// on one line, whole, in order.
pub(crate) fn their_words(history: &[Message], after: &str) -> Vec<String> {
    let Some((start, seen)) = since_last_look(history, after) else {
        return Vec::new();
    };
    let sends = TakenSends::of(history);
    let mut words = Vec::new();
    for (at, m) in history.iter().enumerate().skip(start) {
        if m.role != Role::User || m.removed.is_some() {
            continue;
        }
        let skip = if at == start { seen } else { 0 };
        let skip = skip.max(usize::from(turn_context_of(m).is_some()));
        for block in m.content.iter().skip(skip) {
            let ContentBlock::Text { text, .. } = block else {
                continue;
            };
            if harness_wrote(text) || sends.holds(text) {
                continue;
            }
            let said = ouro_core::waiting::after_unsent(text).unwrap_or(text);
            let said = split_headings(&without_notes(spoken(said))).1;
            let said = said.lines().filter(|l| !l.starts_with("[reaction :"));
            let said = said.flat_map(str::split_whitespace);
            let said = said.collect::<Vec<_>>().join(" ");
            if !said.is_empty() {
                words.push(neutralize_turn_context_tags(&said).into_owned());
            }
        }
    }
    words
}

/// Whether the harness, not a person, put `text` on the user side.
pub(crate) fn harness_wrote(text: &str) -> bool {
    [
        CONTINUE_PROMPT,
        THOUGHT_ONLY_PROMPT,
        CUT_CALL_PROMPT,
        WROTE_CALL_PROMPT,
        GO_ON,
        LET_GO,
        ouro_mind::now::NEWS_PREFIX,
        crate::outbound_record::NOTE_PREFIX,
        crate::outbound_record::UNSAVED_PREFIX,
        crate::outbound_record::SENT_PREFIX,
        ouro_sense_host::host::BRIEF,
    ]
    .iter()
    .chain(&ouro_sense_host::host::CARRY_ON)
    .any(|start| text.starts_with(start))
        || ouro_sense_host::relay::holds_handed(text)
        || ouro_sense_host::relay::is_brought(text)
        || ouro_core::waiting::is_line(text)
}

/// Why a message is left out of a guest's request.
pub(crate) const NOT_FOR_GUESTS: &str = "from a turn of higher trust";

/// `history` as a turn of trust `viewer` is sent it: [`left_in`], without the name of any other
/// chat for a guest.
pub(crate) fn heard_by<'h>(
    viewer: Trust,
    room: Option<&ReplyTo>,
    history: &'h [Message],
    start: usize,
    sends: &TakenSends,
) -> Cow<'h, [Message]> {
    let mut heard = left_in(viewer, room, history, start, sends, &[]);
    if viewer.is_guest() {
        hide_sessions(&mut heard, room);
    }
    heard
}

/// What of `history` a turn of trust `viewer` may hear, borrowed when that is all of it. Each
/// turn's own steps stay with it, and a guest's turn gets what was said in the chat by those above
/// it. A turn whose trust isn't on record counts as above it. From `start` on, the messages are
/// the running turn's. Each message keeps its place; one with nothing left is marked removed, in
/// this copy only. On a retry, `attempts` identifies the earlier openings of this same turn:
/// keep its steps, but not the private context of an earlier or intervening Family turn.
pub(crate) fn left_in<'h>(
    viewer: Trust,
    room: Option<&ReplyTo>,
    history: &'h [Message],
    start: usize,
    sends: &TakenSends,
    attempts: &[usize],
) -> Cow<'h, [Message]> {
    if !viewer.is_guest() {
        return Cow::Borrowed(history);
    }
    let start = start.min(history.len());
    let mut heard = Cow::Borrowed(history);
    // Where the note isn't for this viewer, it gets what it would have without one.
    for (at, message) in history[..start].iter().enumerate() {
        if crate::declined::is_above(message, viewer) {
            heard.to_mut()[at].removed = None;
        }
    }
    // An interrupted turn opens again under the same key, sometimes after unrelated turns.
    let mut answered = std::collections::HashSet::new();
    let mut from = 0;
    while from < start {
        // A note was left between turns, so it belongs to none of them.
        let note = |m: &Message| m.id.as_deref().and_then(crate::outbound_record::note_trust);
        let opens = |m: &Message| turn_context_of(m).is_some() || note(m).is_some();
        let left = note(&history[from]);
        let end = (from + 1..start)
            .find(|&i| left.is_some() || opens(&history[i]))
            .unwrap_or(start);
        let of = left.unwrap_or_else(|| turn_context_of(&history[from]).and_then(trust_of));
        if of.is_none_or(|trust| trust > viewer) {
            let key = crate::resume::turn_key(&history[from]);
            let wrote = keep_said(
                &mut heard.to_mut()[from..end],
                room,
                sends,
                attempts.contains(&from),
                key.is_some_and(|k| answered.contains(k)),
            );
            if let Some(key) = key.filter(|_| wrote) {
                answered.insert(key);
            }
        }
        from = end;
    }
    heard
}

/// Only the opening header, through the trust line. Later evidence can mention
/// other chats and must never supply the address of this one.
fn routing(block: &str) -> Option<String> {
    let (header, trust) = block.split_once("\ntrust: ")?;
    let keys = [
        "time_utc:",
        "sense:",
        "reply_to:",
        "message_id:",
        "sender:",
        "chat:",
        "participants:",
    ];
    let kept = header
        .lines()
        .filter(|l| keys.iter().any(|key| l.starts_with(key)));
    let trust = format!("trust: {}", trust.lines().next()?);
    ouro_mind::prompt::render_turn_context(
        &kept.chain([trust.as_str()]).collect::<Vec<_>>().join("\n"),
    )
}

/// A turn's opening evidence, cut to when it was, who wrote and their trust.
fn when_and_who(block: &str) -> Option<String> {
    let kept = ["time_utc:", "sender:", "trust:"]
        .iter()
        .filter_map(|key| block.lines().find(|line| line.starts_with(key)));
    ouro_mind::prompt::render_turn_context(&kept.collect::<Vec<_>>().join("\n"))
}

/// The trust in a turn's opening evidence.
pub(crate) fn trust_of(block: &str) -> Option<Trust> {
    let line = block.lines().find_map(|l| l.strip_prefix("trust: "))?;
    Trust::ALL
        .into_iter()
        .find(|&trust| line.starts_with(crate::format_trust(trust)))
}

/// A retry keeps its own routing and steps, but not private updates appended to them.
/// Of other turns, leave only what was said in the chat ([`ouro_core::waiting`]).
fn keep_said(
    turn: &mut [Message],
    room: Option<&ReplyTo>,
    sends: &TakenSends,
    retry: bool,
    wrote_before: bool,
) -> bool {
    let sent: Vec<Vec<String>> = (0..turn.len())
        .map(|i| match room {
            Some(room) => crate::sent_to(&turn[i..turn.len().min(i + 2)], room),
            None => Vec::new(),
        })
        .collect();
    // A main-chat fallback suppresses the final answer, but its words aren't in this thread.
    let wrote = wrote_before
        || sent.iter().any(|texts| !texts.is_empty())
        || room.is_some_and(|room| {
            crate::deliveries(turn)
                .iter()
                .any(|d| d.answers(&room.sense, &room.conversation_id))
        });
    // Nobody hears how a habit's run ends.
    let unheard = (turn.first().and_then(turn_context_of))
        .is_some_and(|block| block.lines().any(|line| line == "sense: habit"));
    // A text handed back unsent reached no one, whichever turn sent before it.
    let handed_back = |m: &Message| {
        m.content.iter().any(|b| {
            matches!(b, ContentBlock::Text { text, .. }
                if ouro_core::waiting::after_unsent(text).is_some())
        })
    };
    let back: Vec<bool> = (1..=turn.len())
        .map(|next| turn.get(next).is_some_and(handed_back))
        .collect();
    for ((m, sent), back) in turn.iter_mut().zip(sent).zip(back) {
        // What was sent to this chat from another session.
        if m.proactive_outbound || (retry && m.role == Role::Assistant) {
            continue;
        }
        let evidence = turn_context_of(m).map(|block| {
            if retry {
                routing(block)
            } else {
                when_and_who(block)
            }
        });
        let mut content = std::mem::take(&mut m.content);
        if m.role == Role::Assistant {
            let unsent = wrote
                || unheard
                || back
                || content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
            content.retain(|b| {
                matches!(b, ContentBlock::Text { text, .. } if !unsent && !is_silent_reply(text))
            });
            content.extend(sent.into_iter().map(ContentBlock::text));
        } else {
            content.drain(..usize::from(evidence.is_some()));
            content.retain_mut(|b| match b {
                // What another session sent this chat while the turn ran was said here too.
                ContentBlock::Text { text, .. } if sends.holds(text) => true,
                ContentBlock::Text { text, .. } if !harness_wrote(text) => {
                    *text = without_notes(spoken(text));
                    !text.trim().is_empty() && ouro_core::waiting::after_unsent(text).is_none()
                }
                ContentBlock::Media { .. } => true,
                ContentBlock::ToolResult { .. } => retry,
                _ => false,
            });
            if let Some(evidence) = evidence.flatten()
                && (retry || !content.is_empty())
            {
                content.insert(0, ContentBlock::text(evidence));
            }
        }
        if content.is_empty() {
            m.removed.get_or_insert_with(|| NOT_FOR_GUESTS.into());
        }
        m.content = content;
    }
    wrote
}

/// `text` without what a side turn's hand-back says of it ([`HANDED_BACK`]).
pub(crate) fn without_notes(text: &str) -> String {
    let (mut kept, mut rest) = (String::new(), text);
    while let Some((before, note)) = rest.split_once(HANDED_BACK[0]) {
        kept += before;
        rest = note
            .split_once(HANDED_BACK[1])
            .map_or("", |(_, after)| after);
    }
    kept + rest
}

/// Owed messages arrive quoted before the new message. They are listed separately from
/// the journal and must never be attributed to the person who just spoke.
pub(crate) fn spoken(text: &str) -> &str {
    if text.starts_with("[harness: recovery]") {
        return "";
    }
    if text.starts_with("[harness: owed]") {
        return text.split_once("\n\n").map_or("", |(_, body)| body);
    }
    text
}

/// A cue for judgment, never a speaking rule. Only a named addressee distinguishes a
/// question for one member from a question open to the room.
pub(crate) fn turn_taking(
    history: &[Message],
    req: &crate::TurnRequest,
    agent: &str,
    now: u64,
) -> (String, Vec<crate::rest::Owed>) {
    let mut said = plain_messages(history, req.reply_to.as_ref());
    let current = spoken(&req.message);
    if is_look(&req.message) {
        // It quotes what they wrote, which nobody asks again, and only what was missed is to be said.
        let owed = questions_in(&said, req.group.as_ref(), agent, now).1;
        return (String::new(), owed);
    }
    if !req.clean_context && !current.trim().is_empty() {
        said.push(Said {
            from_agent: false,
            has_send_header: false,
            who: one_line(req.sender_name.as_deref().unwrap_or("someone")),
            at_ms: Some(now),
            message_id: req.reply_to.as_ref().and_then(|to| to.message_id.clone()),
            inbound_key: req.inbound_key.clone(),
            text: current.to_string(),
        });
    }
    questions_in(&said, req.group.as_ref(), agent, now)
}

/// The saved opening still identifies a group when an approval carries no roster.
pub(crate) fn opened_in_group(message: &Message) -> bool {
    turn_context_of(message).is_some_and(|context| {
        context
            .lines()
            .take_while(|line| !line.starts_with("trust: "))
            .any(|line| line == "chat: group" || line.starts_with("chat: group ("))
    })
}

/// The trust of whoever opened the turn that `message` starts.
pub(crate) fn opened_by(message: &Message) -> Option<Trust> {
    turn_context_of(message).and_then(trust_of)
}

/// Whether nobody below Family reads the chat of `history`, by how its newest turn opened, or
/// `None` when that isn't known; and when that turn began. A turn the agent or this machine began
/// says nothing of who reads the chat.
pub(crate) fn family_alone(history: &[Message]) -> Option<(bool, Option<u64>)> {
    let newest = history
        .iter()
        .rev()
        .find(|m| turn_context_of(m).is_some() && opened_by(m) != Some(Trust::Own))?;
    let group = opened_in_group(newest) || newest.group_all_family.is_some();
    let writer = opened_by(newest)?;
    let alone = !writer.is_guest() && (!group || newest.group_all_family == Some(true));
    Some((
        alone,
        turn_context_of(newest).and_then(|c| evidence_of(c).0),
    ))
}

/// A continuation must start with the questions from before this turn's own sends.
pub(crate) fn at_opening(
    history: &[Message],
    req: &crate::TurnRequest,
    agent: &str,
    now: u64,
) -> Vec<crate::rest::Owed> {
    let said = plain_messages(history, req.reply_to.as_ref());
    // An approval carries a reply address but no roster. The saved opening still tells us
    // whether this was a group, where only questions addressed to the agent are its own.
    let without_roster = GroupChat::default();
    let group = req.group.as_ref().or_else(|| {
        history
            .last()
            .is_some_and(opened_in_group)
            .then_some(&without_roster)
    });
    questions_in(&said, group, agent, now).1
}

/// Words that lead up to calling on somebody: "hey Pip", "ok so Pip …".
const LEADS: [&str; 16] = [
    "hey", "hi", "hello", "ok", "okay", "so", "and", "oh", "thanks", "thank", "you", "cheers",
    "good", "morning", "honestly", "please",
];

/// The leads that greet or thank whoever's name comes next.
const GREETINGS: [&str; 6] = ["hey", "hi", "hello", "thanks", "cheers", "morning"];

/// What follows a name that is talked about, besides words in "-ed".
const TALKED_ABOUT: [&str; 26] = [
    "told", "said", "says", "thinks", "thought", "sent", "gave", "got", "gets", "wants", "knows",
    "knew", "made", "makes", "found", "forgot", "never", "already", "just", "went", "seems",
    "needs", "minds", "likes", "here", "comes",
];

/// Names that open many a sentence as another word.
pub(crate) const ALSO_WORDS: [&str; 5] = ["will", "may", "hope", "mark", "grant"];

/// How surely a message calls on somebody it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Call {
    /// It only talks about them, or doesn't name them.
    No,
    /// "Pip remind me at 5" does, "Pip lands at 5" doesn't, and they open alike.
    Maybe,
    /// The same, where the name opens or closes a sentence of its own: "Thanks Kit! Pip remind
    /// me at 5".
    Own,
    /// The same, and that sentence is a question: "Thanks Kit! Can you book it Pip?"
    Asked,
    /// It tags or greets them, sets their name apart, or asks them straight out.
    Sure,
}

/// What of `text`, in lower case, comes after the last time it names `name`.
fn after_last(text: &str, name: &str) -> String {
    let (text, name) = (text.to_lowercase(), name.trim().to_lowercase());
    let word = |&(i, _): &(usize, &str)| {
        !text[..i].ends_with(char::is_alphanumeric)
            && !text[i + name.len()..].starts_with(char::is_alphanumeric)
    };
    let last = text.rmatch_indices(&name).find(word);
    last.map_or_else(String::new, |(i, _)| text[i + name.len()..].to_string())
}

/// The one of `others` that `text` surely calls on: after it names `agent`, or else at all.
fn surely<'a>(text: &str, agent: &str, others: &[&'a str]) -> Option<&'a str> {
    let sure = |text: &str, name: &str| call(text, name) == Call::Sure;
    let called = || others.iter().copied().filter(|name| sure(text, name));
    let rest = after_last(text, agent);
    called()
        .find(|name| sure(&rest, name))
        .or_else(|| called().next())
}

/// Whom `text` calls on: "you" for `agent`, or one of `others`. Somebody else has to be surely
/// called. A call on the agent only has to be possible: it can tell one that wasn't, and never
/// hears of one that is missed. Where both are named, a question is whose sentence it is in.
pub(crate) fn whom<'a>(
    text: &str,
    agent: &str,
    others: impl Iterator<Item = &'a str>,
) -> Option<&'a str> {
    let called = call(text, agent);
    let Some(name) = surely(text, agent, &others.collect::<Vec<_>>()) else {
        return (called > Call::No).then_some("you");
    };
    // "Thanks Kit! Pip I need a table. Can you book it?" goes on asking the agent.
    let goes_on = || {
        let rest = after_last(text, agent);
        rest.contains(['?', '？']) && call(&rest, name) < Call::Sure
    };
    let agents = called >= Call::Asked || (called == Call::Own && goes_on());
    Some(if agents { "you" } else { name })
}

/// Which of `others` `text` may call on, when it may call on `agent` too.
pub(crate) fn or_you<'a>(
    text: &str,
    agent: &str,
    others: impl Iterator<Item = &'a str>,
) -> Option<&'a str> {
    let others: Vec<_> = others.collect();
    let possibly = || {
        let mut others = others.iter().copied();
        others.find(|name| call(text, name) > Call::No)
    };
    match call(text, agent) {
        Call::No | Call::Maybe => None,
        Call::Own | Call::Asked => surely(text, agent, &others).or_else(possibly),
        // "Pip, can you add @Kit?" tags Kit and asks the agent.
        Call::Sure => surely(&text.replace('@', ""), agent, &others).or_else(|| {
            // "Thanks Pip! Can you book it Kit?" asks Kit in a sentence without the agent.
            let asked =
                |s: &str, name: &str| !crate::room::names(s, agent) && call(s, name) == Call::Asked;
            let ends = ['.', '!', '?', '？', '…', '\n'];
            let mut sentences = text.split_inclusive(ends);
            sentences.find_map(|s| others.iter().copied().find(|name| asked(s, name)))
        }),
    }
}

/// Whether a message that calls on somebody else is plainly not the agent's: it doesn't name it,
/// has no second sentence, asks nobody at large, and asks for nothing after a thank-you.
/// "Thanks Kit! Can you book a table?" may be anyone's.
pub(crate) fn only_theirs(text: &str, agent: &str) -> bool {
    const AT_LARGE: [&str; 10] = [
        "everyone",
        "everybody",
        "anyone",
        "anybody",
        "someone",
        "somebody",
        "all",
        "guys",
        "folks",
        "team",
    ];
    const THANKS: [&str; 4] = ["thanks", "thank", "cheers", "ta"];
    const REQUESTS: [&str; 5] = ["can", "could", "would", "will", "please"];
    let lower = text.to_lowercase();
    let any = |list: &[&str]| {
        let mut words = lower.split(|c: char| !c.is_alphanumeric());
        words.any(|w| list.contains(&w))
    };
    // "Thanks Kit 🙏 Can you book a table?" has no stop between the two.
    let asks = any(&REQUESTS) || text.contains(['?', '？']);
    if any(&AT_LARGE) || (any(&THANKS) && asks) {
        return false;
    }
    let more = |(i, c): (usize, char)| {
        let rest = &text[i + c.len_utf8()..];
        ['.', '!', '?', '？', '…', '\n'].contains(&c)
            && rest.starts_with(char::is_whitespace)
            && rest.contains(char::is_alphanumeric)
    };
    let text_lines = text.lines().filter(|l| l.contains(char::is_alphanumeric));
    text_lines.count() < 2 && !text.char_indices().any(more) && !crate::room::names(text, agent)
}

/// How surely `text` calls on `name`, or on its first name.
fn call(text: &str, name: &str) -> Call {
    let name = name.trim().to_lowercase();
    let first = name.split_whitespace().next().unwrap_or_default();
    let text = text.to_lowercase().replace('’', "'");
    let mut best = Call::No;
    for line in text.lines() {
        for name in [name.as_str(), first] {
            if name.is_empty() {
                continue;
            }
            for (i, _) in line.match_indices(name) {
                let (before, after) = (&line[..i], &line[i + name.len()..]);
                if !before.ends_with(char::is_alphanumeric)
                    && !after.starts_with(char::is_alphanumeric)
                {
                    best = best.max(called(before.trim(), name, after));
                }
            }
        }
    }
    best
}

/// How surely `name` between `before` and `after`, all in lower case, is called on.
fn called(before: &str, name: &str, after: &str) -> Call {
    const HELPERS: [&str; 13] = [
        "is", "are", "was", "has", "have", "does", "did", "do", "will", "would", "can", "could",
        "should",
    ];
    const ASKS: [&str; 10] = [
        "what", "what's", "when", "where", "who", "why", "how", "which", "any", "please",
    ];
    const WHOM: [&str; 9] = [
        "you", "it", "that", "this", "there", "we", "i", "they", "anyone",
    ];
    let word = |c: char| c.is_alphanumeric() || c == '\'';
    let words = |text: &str| -> Vec<String> {
        let words = text.split(|c| !word(c)).filter(|w| !w.is_empty());
        words.map(str::to_string).collect()
    };
    let any = |of: &[String], list: &[&str]| of.iter().any(|w| list.contains(&w.as_str()));
    let maybe = |yes: bool| if yes { Call::Maybe } else { Call::No };
    let sure = |yes: bool| if yes { Call::Sure } else { Call::No };
    let (led, next) = (words(before), words(after));
    let ends = next.is_empty();
    // "And me. So Pip, …" opens a sentence.
    let sentence = words(
        before
            .rsplit(['.', '!', '?', '…', ':'])
            .next()
            .unwrap_or_default(),
    );
    // "Have you met Pip?" and "did @Pip book it?" ask somebody about them.
    const DONE_TO: [&str; 12] = [
        "met", "thank", "thanked", "paid", "texted", "called", "emailed", "messaged", "invited",
        "pinged", "reminded", "asked",
    ];
    const DID: [&str; 6] = ["did", "has", "have", "does", "is", "was"];
    let is = |w: &String, list: &[&str]| list.contains(&w.as_str());
    let asks_of = !before.ends_with([',', '@'])
        && matches!(&sentence[..], [led @ .., helper, you, verb]
            if led.iter().all(|w| is(w, &LEADS))
                && is(helper, &HELPERS) && you == "you" && is(verb, &DONE_TO));
    // "No idea where it is 😅 @Pip can you look?" and "who is that @Pip, any idea?" ask them.
    let tagged = before.strip_suffix('@').map(str::trim_end);
    let did = tagged.is_some_and(|led| led.ends_with(char::is_alphanumeric))
        && sentence.last().is_some_and(|w| is(w, &DID))
        && after.trim_start().starts_with(char::is_alphanumeric)
        && !(is(&next[0], &HELPERS) && next.get(1).is_some_and(|w| w == "you"));
    if asks_of || did {
        return Call::No;
    }
    if before.ends_with('@') {
        return Call::Sure;
    }
    let opens = sentence.iter().all(|w| LEADS.contains(&w.as_str()));
    // The rest of the name's sentence. A stop inside "7.30" doesn't end it.
    let stop = after.char_indices().find(|&(i, c)| {
        let rest = &after[i + c.len_utf8()..];
        ['.', '!', '?', '？', '…'].contains(&c) && !rest.starts_with(char::is_alphanumeric)
    });
    let rest = stop.map_or(after, |(i, _)| &after[..i]);
    let own = |yes: bool| match stop {
        _ if !yes => Call::No,
        Some((_, '?' | '？')) => Call::Asked,
        _ => Call::Own,
    };
    let apart = after
        .trim_start()
        .starts_with([',', ':', '!', '?', '.', '…', '-', '—']);
    if !opens && !before.ends_with([',', '.', '!', '?', ':', '…']) {
        // "You're a star Pip" and "what do you think Pip?", but not "did you ask Pip".
        const TO: [&str; 25] = [
            "ask", "asked", "tell", "told", "and", "or", "with", "to", "for", "from", "by",
            "about", "than", "like", "see", "of", "is", "text", "call", "remind", "seen", "invite",
            "message", "ping", "meet",
        ];
        const KIND: [&str; 7] = [
            "you're", "thanks", "thank", "cheers", "ta", "night", "sorry",
        ];
        // "Kit and Pip, can you both come?"
        if before.ends_with(" and") && apart && any(&words(rest), &["you", "both"]) {
            return own(true);
        }
        if !words(rest).is_empty() || any(&led[led.len() - 1..], &TO) {
            return Call::No;
        }
        // "Sorry, can you help Kit?" thanks nobody.
        let asks = any(&sentence, &HELPERS) || any(&sentence, &["please"]);
        let asked =
            matches!(stop, Some((_, '?' | '？'))) || any(&sentence, &["you", "your", "please"]);
        // "Kit, can you feed Pip?" and "Kit can you feed Pip?" are Kit's.
        let theirs = sentence
            .get(1)
            .is_some_and(|w| HELPERS.contains(&w.as_str()))
            && sentence.get(2).is_some_and(|w| w == "you")
            && !(any(&sentence[..1], &LEADS) || any(&sentence[..1], &ASKS));
        let alone = !theirs
            && !before
                .rsplit(['.', '!', '?', '…', ':'])
                .next()
                .is_some_and(|s| s.contains(','));
        let possible = if alone { own(asked) } else { maybe(asked) };
        return sure(ends && any(&sentence, &KIND) && !asks).max(possible);
    }
    if ends {
        // "Who booked it? Pip." is an answer.
        let answers = sentence.is_empty() && !before.is_empty();
        let marked = before.ends_with(',') || after.contains(['?', '？', '!']);
        return sure((opens && !answers) || marked);
    }
    let asked = after.contains(['?', '？']);
    let helps = HELPERS.contains(&next[0].as_str());
    let second = next.get(1).map_or("", String::as_str);
    if next[0] == "and" || next[0] == "or" {
        // "Pip and Kit, are you both free?", but not "Pip and I are here, are you coming Kit?"
        if !opens || ["i", "me", "my"].contains(&second) {
            return Call::No;
        }
        let you = next.get(3).is_some_and(|w| w == "you");
        let helps = (next.get(2)).is_some_and(|w| HELPERS.contains(&w.as_str()));
        return sure(you && helps).max(maybe(any(&next, &["you", "both"])));
    }
    // "Nora, Kit and I are vegetarian, can you find a place?" lists her.
    // unseen: only these words are checked for a list; the message itself is left whole
    let listed = after.starts_with(',')
        && (next.windows(2).take(3)).any(|w| w[0] == "and" && ["i", "me"].contains(&w[1].as_str()));
    if listed {
        return if opens { own(true) } else { Call::No };
    }
    if apart || (helps && second == "you") {
        return Call::Sure;
    }
    if ALSO_WORDS.contains(&name) || after.starts_with('\'') {
        return Call::No;
    }
    let greeted = opens
        && (before.ends_with("thank you")
            || sentence
                .last()
                .is_some_and(|w| GREETINGS.contains(&w.as_str())));
    // "Nora is there already, can you …?" asks somebody else.
    let clause = after.split([',', '.', '!', '…']).next();
    let asks = helps && clause.is_some_and(|c| c.contains(['?', '？']));
    if greeted || ASKS.contains(&next[0].as_str()) || (asks && WHOM.contains(&second)) {
        return Call::Sure;
    }
    let maybe = |yes: bool| match yes {
        true if opens => own(true),
        yes => maybe(yes),
    };
    if helps {
        return maybe(asked);
    }
    // "Pip got a minute?", but not "Pip got it".
    if ["got", "just", "here"].contains(&next[0].as_str()) {
        return maybe(asked);
    }
    let about = next[0].ends_with("ed") && next[0] != "need";
    maybe(!about && !TALKED_ABOUT.contains(&next[0].as_str()))
}

fn questions_in(
    said: &[Said],
    group: Option<&GroupChat>,
    agent: &str,
    now: u64,
) -> (String, Vec<crate::rest::Owed>) {
    let mut questions = Vec::new();
    let others = |s: &Said| {
        let who = s.who.clone();
        let people = group.map_or(&[][..], |group| &group.participants);
        people
            .iter()
            .map(|p| {
                p.friend
                    .as_ref()
                    .map_or(p.handle.as_str(), |(name, _)| name.as_str())
            })
            .filter(move |name| one_line(name) != who)
    };
    let recent_start = said.len().saturating_sub(20);
    let mut unanswered: usize = 0;
    for (index, s) in said.iter().enumerate() {
        if s.from_agent {
            questions
                .retain(|(_, target): &(&Said, &str)| *target != "you" && *target != "the room");
            unanswered += usize::from(index >= recent_start);
            continue;
        }
        questions.retain(|(ask, target)| {
            !target.eq_ignore_ascii_case(&s.who) && (*target != "the room" || ask.who == s.who)
        });
        let words = split_headings(&s.text).1;
        let text = one_line(&words);
        let target = group.map_or("you", |_| {
            whom(&words, agent, others(s)).unwrap_or("the room")
        });
        if target == "you" {
            unanswered = 0;
        } else if target == "the room" && !text.contains(['?', '？']) {
            unanswered = unanswered.saturating_sub(1);
        }
        if !text.contains(['?', '？']) {
            continue;
        }
        questions.push((s, target));
    }
    let owed: Vec<_> = questions
        .iter()
        .filter(|(_, target)| *target == "you")
        .map(|(s, _)| {
            crate::rest::Owed::new(s.message_id.clone(), s.inbound_key.clone(), &s.who, &s.text)
        })
        .collect();
    if group.is_none() {
        return (alive(said, now).unwrap_or_default(), owed);
    }
    let whose = questions.last().map_or_else(
        || "no open question".to_string(),
        |(s, target)| {
            let age = s
                .at_ms
                .map(|at| format!(" {} ago", ouro_mind::now::ago(now.saturating_sub(at))))
                .unwrap_or_default();
            let cue = match *target {
                "you" => ": owed",
                "the room" => "",
                _ if only_theirs(&split_headings(&s.text).1, agent)
                    && crate::room::answers(&s.text) != Some("you") =>
                {
                    "; not you"
                }
                _ => "",
            };
            let or = or_you(&split_headings(&s.text).1, agent, others(s)).map_or_else(
                || one_line(target),
                |name| format!("{} or you", one_line(name)),
            );
            format!("{} asked {or}{age}{cue}", s.who)
        },
    );
    let recent = &said[recent_start..];
    let yours = recent.iter().filter(|s| s.from_agent).count();
    (
        format!(
            "whose turn (estimate): {whose}\nrhythm: you said {yours} of last {}; {unanswered} of yours went unanswered; {} owed by you. You're a member of the group. Give the person asked room to answer; join when you have something to add.",
            recent.len(),
            owed.len()
        ),
        owed,
    )
}

/// How a one-to-one conversation is moving, while both sides are in it: a friendship is never
/// owed, so `owed` alone reads every one of them as finished. `None` when it isn't a conversation.
fn alive(said: &[Said], now: u64) -> Option<String> {
    let mut at = 0;
    let (mut theirs, mut yours) = (0, 0);
    for s in said {
        // A message sent outside a turn here has no time of its own.
        at = s.at_ms.unwrap_or(at);
        if now.saturating_sub(at) <= LIVE_WINDOW_MS {
            *(if s.from_agent {
                &mut yours
            } else {
                &mut theirs
            }) += 1;
        }
    }
    if theirs.min(yours) < LIVE_EACH {
        return None;
    }
    let who = &said.iter().rfind(|s| !s.from_agent)?.who;
    // The message this turn answers is the last one, and isn't unanswered yet.
    let waiting = said.iter().rev().take_while(|s| !s.from_agent).count();
    let quiet = match waiting.saturating_sub(1) {
        0 => String::new(),
        n => format!("; you stayed quiet after the {n} before this one"),
    };
    Some(format!(
        "this conversation is alive: {theirs} from {who} and {yours} from you in the last hour{quiet}. Owing nothing doesn't finish it: if you're curious about something, disagree, or have something to tell them, say it. Rest when they're leaving or it has run its course."
    ))
}

/// The time, sender and inline reply target from the harness's `<turn_context>` block.
pub(crate) fn evidence_of(block: &str) -> (Option<u64>, Option<String>, Option<String>) {
    let line = |key: &str| {
        block
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .map(str::trim)
    };
    let at = line("time_utc:").and_then(|t| ouro_arc::parse_iso8601_utc_ms(t).ok());
    let who = line("sender:")
        .map(|s| s.split(" (friend_id:").next().unwrap_or(s).trim())
        .filter(|s| !s.is_empty() && *s != "unknown" && !s.starts_with("friend_id:"))
        .map(str::to_string);
    let id = line("message_id:")
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    (at, who, id)
}

/// `text` on one line, whitespace collapsed, look-alike harness tags made inert, and cut to
/// [`RECENT_TEXT_CHARS`] characters.
pub(crate) fn one_line(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    ouro_core::outside::closed(cut(&neutralize_turn_context_tags(&flat), RECENT_TEXT_CHARS))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::outbound_record::{live_guidance, note_text, send_id};
    use ouro_mind::prompt::attach_turn_context;
    use serde_json::json;

    fn t0() -> u64 {
        ouro_arc::parse_iso8601_utc_ms("2025-12-10T09:00:00Z").unwrap()
    }

    fn inbound(sender: &str, at_ms: u64, text: &str) -> Message {
        let evidence = format!(
            "time_utc: {}\nsense: teams\nsender: {sender} (friend_id: f-1)\ntrust: Friend",
            crate::format_utc_iso8601(at_ms)
        );
        attach_turn_context(&Message::user_text(text), &evidence)
    }

    #[test]
    fn reads_the_mirror_when_sqlite_has_nothing_and_says_when_it_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        assert_eq!(
            chat_history(&arc, dir.path(), "teams:c").unwrap(),
            Vec::new()
        );
        let path = session_history_path(dir.path(), "teams:c");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json").unwrap();
        assert!(chat_history(&arc, dir.path(), "teams:c").is_err());
    }

    #[test]
    fn a_heading_hides_no_name_and_asks_no_question() {
        let mut req = crate::TurnRequest::new("imessage:g", "");
        req.group = Some(GroupChat::default());
        let owed = |req: &mut crate::TurnRequest, text: &str| {
            req.message = text.into();
            turn_taking(&[], req, "Blue", t0()).1.len()
        };
        let quoted = "[message m1, replying to you: \"Lunch?\" (message a1)]\nBlue, ";
        assert_eq!(owed(&mut req, &format!("{quoted}when is it?")), 1);
        assert_eq!(owed(&mut req, &format!("{quoted}sounds good")), 0);
        let thread = "[message m2, replying to a thread. Its newest message, 2 h earlier, from you: \"Lunch?\" (message a2). Its first, from them: \"Hungry?\" (message m1)]\nBlue, ";
        assert_eq!(owed(&mut req, &format!("{thread}when is it?")), 1);
        assert_eq!(owed(&mut req, &format!("{thread}sounds good")), 0);
    }

    #[test]
    fn a_live_one_to_one_says_so_even_when_nothing_is_owed() {
        const MIN: u64 = 60_000;
        let mut req = crate::TurnRequest::new("a2a:peer", "Recap: all shipped, no reply needed.");
        req.sender_name = Some("Pat".into());
        let mut history = Vec::new();
        for n in 0..3 {
            history.push(inbound("Pat", t0() + n * MIN, "I like the open ring."));
            history.push(Message::assistant_text("So do I."));
        }
        let now = t0() + 5 * MIN;
        let (line, owed) = turn_taking(&history, &req, "Blue", now);
        assert!(owed.is_empty());
        assert!(
            line.starts_with(
                "this conversation is alive: 4 from Pat and 3 from you in the last hour. "
            ),
            "{line}"
        );

        // It is dying: Pat kept writing and got silence.
        for _ in 0..2 {
            history.push(inbound("Pat", now, "Another update."));
            history.push(Message::assistant_text("NO_REPLY"));
        }
        let (line, _) = turn_taking(&history, &req, "Blue", now);
        assert!(
            line.contains("you stayed quiet after the 2 before this one"),
            "{line}"
        );

        // An hour on, or after a question and its answer, there is no conversation to keep.
        let later = now + 61 * MIN;
        assert_eq!(turn_taking(&history, &req, "Blue", later).0, "");
        assert_eq!(turn_taking(&history[..2], &req, "Blue", now).0, "");
    }

    #[test]
    fn room_estimate_keeps_unanswered_questions_but_not_duplicated_harness_quotes() {
        use ouro_sense_host::identity::{GroupChat, Participant};
        let mut req = crate::TurnRequest::new("teams:club", "Pat, your turn?");
        req.group = Some(GroupChat {
            name: None,
            participants: vec![Participant {
                saved: None,
                handle: "Pat".into(),
                friend: None,
            }],
        });
        req.sender_name = Some("Sam".into());
        let mut history = vec![inbound("Pat", t0(), "just reading"); 19];
        history.push(Message::assistant_text("Does anyone need a copy?"));
        let (room, _) = turn_taking(&history, &req, "Blue", t0());
        assert!(
            room.contains("you said 1 of last 20; 1 of yours went unanswered"),
            "{room}"
        );
        req.message =
            "[harness: owed] Before the message below, ...\n  > Blue, what time?\n\nThanks".into();
        assert!(turn_taking(&history, &req, "Blue", t0()).1.is_empty());
        req.message = "Who has a copy?".into();
        assert!(
            turn_taking(&history, &req, "Blue", t0())
                .0
                .contains("asked the room")
        );
    }

    #[test]
    fn a_reply_the_output_limit_cut_is_one_reply_and_what_they_said_during_it_is_theirs() {
        let mut steered = Message::user_text(CONTINUE_PROMPT);
        steered.content.push(ContentBlock::text("At noon?"));
        let mut history = vec![
            inbound("Ari", t0(), "When is it?"),
            Message::assistant_text("At fo"),
            Message::user_text(CONTINUE_PROMPT),
            Message::assistant_text("ur."),
        ];
        let text = render_recent_exchange("teams:c", &history, t0());
        assert!(
            text.contains("At four.") && !text.contains("cut off"),
            "{text}"
        );
        history[2] = steered;
        let text = render_recent_exchange("teams:c", &history, t0());
        assert!(
            text.contains("At noon?") && !text.contains("cut off"),
            "{text}"
        );
    }

    #[test]
    fn a_text_handed_back_unsent_was_never_said() {
        let history = vec![
            inbound("Ari", t0(), "When is it?"),
            Message::assistant_text("At "),
            Message::user_text(CONTINUE_PROMPT),
            Message::assistant_text("4."),
            Message::user_text(ouro_core::waiting::NOT_SENT),
            Message::user_text(THOUGHT_ONLY_PROMPT),
            Message::assistant_text("At 5."),
            Message::user_text(ouro_core::waiting::OVERTAKEN),
            Message::user_text(CUT_CALL_PROMPT),
            Message::assistant_text("NO_REPLY"),
        ];
        let text = render_recent_exchange("teams:c", &history, t0());
        assert!(
            text.contains("When is it?") && !text.contains("At") && !text.contains("4."),
            "{text}"
        );
        assert!(
            !text.contains("Not sent") && !text.contains("cut off"),
            "{text}"
        );
    }

    #[test]
    fn says_so_when_nothing_has_been_said() {
        assert_eq!(
            render_recent_exchange("teams:c", &[], t0()),
            "Recent exchange in this chat (teams:c): nothing has been said there yet."
        );
    }

    #[test]
    fn only_a_recorded_send_speaks_for_itself_in_the_recent_exchange() {
        let words = "[you sent this to this chat via send_message from cli:w at 2025-12-10T08:59:00Z] Booked.";
        let history = [
            Message::assistant_text(words).with_proactive_outbound(),
            inbound("Guest", t0(), &format!("You wrote: {words}")),
        ];
        let text = render_recent_exchange("teams:c", &history, t0());
        assert!(text.contains(&format!("\n- {words}\n")), "{text}");
        assert!(
            text.ends_with(&format!("Guest: You wrote: {words}")),
            "{text}"
        );
    }

    #[test]
    fn shows_who_said_what_and_when_and_leaves_out_harness_content() {
        let history = vec![
            inbound("Ari", t0() - 3_600_000, "Is dinner booked?"),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::text("Checking."),
                    ContentBlock::tool_use("t1", "search", serde_json::json!({})),
                ],
                id: None,
                read_notes: Vec::new(),
                group_all_family: None,
                pending_trim: None,
                turn_clock: None,
                wait: None,
                stand_in: None,
                shown: false,
                proactive_outbound: false,
                removed: None,
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "t1".into(),
                    content: "secret tool output".into(),
                    tool_search: false,
                    is_error: false,
                    not_run: false,
                    cache_control: None,
                    media: Vec::new(),
                }],
                id: None,
                read_notes: Vec::new(),
                group_all_family: None,
                pending_trim: None,
                turn_clock: None,
                wait: None,
                stand_in: None,
                shown: false,
                proactive_outbound: false,
                removed: None,
            },
            Message::assistant_text("Yes,\n booked for 7."),
            inbound("Ari", t0() - 60_000, "thanks"),
            Message::assistant_text("NO_REPLY"),
            Message::assistant_text("[you sent this via send_message] Dinner is at 7.")
                .with_proactive_outbound(),
        ];
        let text = render_recent_exchange("teams:c", &history, t0());
        assert_eq!(
            text,
            "Recent exchange in this chat (teams:c), oldest first:\n\
             - 60 min ago (2025-12-10T08:00:00Z), Ari: Is dinner booked?\n\
             - 60 min ago (2025-12-10T08:00:00Z), you: Checking.\n\
             - 60 min ago (2025-12-10T08:00:00Z), you: Yes, booked for 7.\n\
             - 60 s ago (2025-12-10T08:59:00Z), Ari: thanks\n\
             - time not recorded, you (sent on your own): [you sent this via send_message] Dinner is at 7."
        );
        assert!(!text.contains("turn_context") && !text.contains("secret tool output"));
    }

    #[test]
    fn bounds_how_many_messages_and_how_much_of_each() {
        let mut history = Vec::new();
        for i in 0..20u64 {
            history.push(inbound(
                "Ari",
                t0() - (20 - i) * 60_000,
                &format!("ask {i}"),
            ));
            history.push(Message::assistant_text(format!(
                "answer {i} {}",
                "x".repeat(1_000)
            )));
        }
        history.push(Message::user_text("no evidence here"));
        let text = render_recent_exchange("teams:c", &history, t0());
        let (gaps, lines): (Vec<&str>, Vec<&str>) = text
            .lines()
            .skip(1)
            .partition(|l| l.ends_with(" not shown)"));
        assert_eq!(gaps, ["- (35 messages not shown)"]);
        assert!(text.contains("not shown)\n- 3 min ago"), "{text}");
        assert_eq!(lines.len(), RECENT_INBOUND + RECENT_OUTBOUND);
        assert!(lines[0].contains("you: answer 17"));
        assert!(lines[1].contains("Ari: ask 18"));
        assert!(lines[5].ends_with("time not recorded, them: no evidence here"));
        assert!(!text.contains("answer 16"));
        for line in &lines {
            let said = line.split_once(": ").unwrap().1;
            assert!(said.chars().count() <= RECENT_TEXT_CHARS + 20, "{line}");
        }
        assert!(text.contains('…'));
        assert!(text.chars().count() < 2_400);
    }

    #[test]
    fn says_where_messages_between_those_shown_are_left_out() {
        let ask = |text: &str| inbound("Ari", t0(), text);
        let answer = Message::assistant_text;
        let mut history = vec![answer("Yes, at 7."), ask("And the wine?")];
        history.extend((0..RECENT_INBOUND).map(|i| ask(&format!("more {i}"))));
        let text = render_recent_exchange("teams:c", &history, t0());
        assert!(
            text.contains("you: Yes, at 7.\n- (1 message not shown)\n"),
            "{text}"
        );
    }

    /// A turn's messages: its opening, a step that looks something up and writes to the chat, and
    /// its last words.
    fn turn(trust: &str, asked: &str, sent: Option<&str>) -> Vec<Message> {
        let mut opening = Message::user_text(asked);
        let evidence = format!("time_utc: now\nsender: Robin (friend_id: robin)\ntrust: {trust}");
        let block = ouro_mind::prompt::render_turn_context(&format!("{evidence}\nBOARD")).unwrap();
        opening.content.insert(0, ContentBlock::text(block));
        let mut calls = vec![
            ContentBlock::text("THINKING ALOUD"),
            ContentBlock::tool_use("look", "read_file", json!({"path": "LOOKED"})),
        ];
        let mut results = vec![ContentBlock::tool_result("look", "FOUND", false)];
        for (id, chat, text) in [
            ("here", "orchard", sent),
            ("there", "other", Some("ELSEWHERE")),
        ] {
            let Some(text) = text else { continue };
            let to = json!({"sense": "chat", "conversation_id": chat, "text": text});
            calls.push(ContentBlock::tool_use(id, "send_message", to));
            results.push(ContentBlock::tool_result(
                id,
                r#"{"delivered": true}"#,
                false,
            ));
        }
        results.extend(
            [
                "and pears?",
                "[harness: now] NEWS",
                "[from your own session elsewhere] NOTE",
                "[you sent this to this chat via the app at now] HELD",
                "[from your session elsewhere, for this chat; HANDED",
                "[You are answering beside yourself. BRIEF",
                "[Sam has waited 40 s for your reply; WAITED",
            ]
            .map(ContentBlock::text),
        );
        let (calls, results) = (Message::assistant(calls), Message::user(results));
        vec![
            opening,
            calls,
            results,
            Message::assistant_text("LAST WORDS"),
        ]
    }

    fn heard(viewer: Trust, history: &[Message]) -> (Vec<Message>, String) {
        let room = ReplyTo {
            sense: "chat".into(),
            conversation_id: "orchard".into(),
            message_id: None,
            in_reply_to: None,
        };
        let heard = heard_by(
            viewer,
            Some(&room),
            history,
            history.len(),
            &TakenSends::of(history),
        )
        .into_owned();
        let sent = format!("{:?}", ouro_core::message::sendable_messages(&heard));
        (heard, sent)
    }

    #[test]
    fn a_chats_words_are_shared_and_steps_are_not() {
        for (trust, viewer) in [
            ("Family (saved)", Trust::Friend),
            ("Own (your own work) (task)", Trust::Friend),
            ("Friend (saved)", Trust::Acquaintance),
        ] {
            let history = turn(trust, "Apples?", None);
            let (kept, sent) = heard(viewer, &history);
            assert_eq!(kept.len(), history.len(), "each message keeps its number");
            for said in ["sender: Robin", "Apples?", "and pears?", "LAST WORDS"] {
                assert!(sent.contains(said), "{said}: {sent}");
            }
            for unsaid in [
                "BOARD",
                "ALOUD",
                "LOOKED",
                "FOUND",
                "ELSEWHERE",
                "NEWS",
                "NOTE",
                "HELD",
                "HANDED",
                "BRIEF",
                "WAITED",
            ] {
                assert!(!sent.contains(unsaid), "{unsaid}: {sent}");
            }
            // Once a turn writes with `send_message`, its last words reach no one.
            let (_, sent) = heard(viewer, &turn(trust, "Apples?", Some("Two baskets.")));
            assert!(
                sent.contains("Two baskets.") && !sent.contains("LAST WORDS"),
                "{sent}"
            );
            assert!(!sent.contains("ELSEWHERE"), "{sent}");
        }
    }

    #[test]
    fn a_guest_never_hears_a_fallback_or_the_final_text_it_suppressed() {
        let room = room_in("chat:orchard#fruit").unwrap();
        let mut history = turn("Family (saved)", "Apples?", None);
        history.truncate(1);
        let input =
            json!({"sense":"chat", "conversation_id":"chat:orchard#fruit", "text":"MAIN ONLY"});
        let receipt = json!({"delivered":true, "sense":"chat", "conversation_id":"orchard",
            "session":"chat:orchard", "thread_fallback":"sent to main"});
        history.extend([
            Message::assistant(vec![ContentBlock::tool_use("m", "send_message", input)]),
            Message::user(vec![ContentBlock::tool_result(
                "m",
                receipt.to_string(),
                false,
            )]),
            Message::assistant_text("NOT SHARED"),
            Message::user_text(ouro_core::waiting::NOT_SENT),
            Message::assistant_text("PRIVATE"),
        ]);
        let heard = heard_by(
            Trust::Friend,
            Some(&room),
            &history,
            history.len(),
            &TakenSends::of(&history),
        );
        let words = ouro_core::message::sendable_messages(&heard);
        assert_eq!(words.len(), 1, "{words:?}");
        assert!(words[0].text().contains("Apples?"));
        history[0] = crate::resume::mark(history[0].clone(), "orchard:one");
        let mut retry = turn("Family (saved)", "Continue", None);
        retry[0] = crate::resume::mark(retry[0].clone(), "orchard:one");
        history.extend(retry);
        history.extend(turn("Family (saved)", "Anything else?", None));
        let heard = heard_by(
            Trust::Friend,
            Some(&room),
            &history,
            history.len(),
            &TakenSends::of(&history),
        );
        let visible = format!("{:?}", ouro_core::message::sendable_messages(&heard));
        assert_eq!(visible.matches("LAST WORDS").count(), 1, "{visible}");
        assert!(!visible.contains("PRIVATE") && !visible.contains("MAIN ONLY"));
    }

    #[test]
    fn a_send_a_turn_was_handed_is_shown_to_guests_and_in_the_recent_exchange() {
        let mut history = turn("Family (saved)", "Apples?", None);
        let exchange = |history: &[Message]| render_recent_exchange("chat:orchard", history, 0);
        // Nothing on record says a send reached this turn, so the line proves nothing.
        assert!(!heard(Trust::Friend, &history).1.contains("HELD"));
        assert!(!exchange(&history).contains("HELD"));

        // Nor does the id of another send.
        let line = "[you sent this to this chat via the app at now] HELD";
        history[0].read_notes = vec![send_id("key", "[you sent this to this chat via x] No")];
        assert!(!heard(Trust::Friend, &history).1.contains("HELD"));
        assert!(!exchange(&history).contains("HELD"));

        // The id can be on any message: a turn that went on after an approval saves it later.
        history[3].read_notes = vec![send_id("key", line)];
        let (_, sent) = heard(Trust::Friend, &history);
        assert_eq!(sent.matches("HELD").count(), 1, "{sent}");
        assert!(!sent.contains("NEWS") && !sent.contains("NOTE"), "{sent}");
        let exchange = exchange(&history);
        assert_eq!(exchange.matches("HELD").count(), 1, "{exchange}");
        assert!(exchange.contains(&format!("\n- {line}")), "{exchange}");
    }

    #[test]
    fn a_guests_turn_never_sees_the_name_of_another_chat() {
        const AT: u64 = 1_766_241_000_000;
        // One line from each writer, about session `from`. The first notes had no time.
        let lines = |from: &str| {
            let handed = ouro_sense_host::relay::Handed {
                from,
                text: "THREE",
                in_reply_to: None,
                key: "k",
            };
            [
                note_text(from, AT, "ONE [at noon]"),
                live_guidance("the Control API", Some(from), AT, "TWO"),
                handed.framed(),
                format!("[from your own session {from}] FOUR, at 2026-12-20T14:30:00Z]"),
            ]
        };
        let sam = lines("imessage:Sam at +15550100");
        // This chat's own side turn, and words that only look like a name.
        let ours = live_guidance("send_message", Some("chat:orchard#side"), AT, "FIVE");
        let plain = live_guidance("send_message", None, AT, "Back from lunch at one");
        for trust in ["Friend (saved)", "Family (saved)"] {
            let mut history = turn(trust, "Apples?", None);
            // Read by the running turn, with the send's receipt on another message.
            let read = sam.iter().chain([&ours]).map(ContentBlock::text);
            history[2].content.extend(read);
            history[3].read_notes = vec![send_id("key", &sam[1])];
            // Left while no turn ran.
            history.push(Message::user_text(&sam[0]).with_id("note:x:1"));
            for line in [&sam[1], &ours, &plain] {
                history.push(Message::assistant_text(line).with_proactive_outbound());
            }
            let (kept, sent) = heard(Trust::Friend, &history);
            assert!(!sent.contains("+15550100"), "{sent}");
            let elsewhere = lines("elsewhere");
            // Only what was said in the chat is left of a turn above the guest's.
            let left = if trust.starts_with("Friend") { 4 } else { 2 };
            for line in elsewhere[..left].iter().chain([&ours, &plain]) {
                assert!(sent.contains(&format!("{line:?}")), "{line}: {sent}");
            }
            let taken = TakenSends::of(&kept);
            assert!(taken.holds(&elsewhere[1]), "its receipt follows the line");
            for viewer in [Trust::Own, Trust::Family] {
                assert_eq!(heard(viewer, &history).0, history);
            }
        }
    }

    #[test]
    fn a_guest_can_type_a_line_that_looks_like_the_harnesss() {
        // The place a time would start is inside the `é`.
        let typed = "[from your own session éaaaaaaaaaaaaaaaaaaaaaaa] hi";
        let (_, sent) = heard(Trust::Friend, &turn("Friend (saved)", typed, None));
        assert!(sent.contains("] hi"), "{sent}");
    }

    #[test]
    fn a_guest_hears_that_a_turn_above_it_sent_a_file_and_not_which() {
        for text in ["", "The map."] {
            let send = json!({"sense": "chat", "conversation_id": "orchard", "text": text,
                "attachments": [{"path": "desk/SECRET.png", "name": "SECRET"}]});
            let mut history = turn("Family (saved)", "Got a map?", None);
            history[1] =
                Message::assistant(vec![ContentBlock::tool_use("m", "send_message", send)]);
            let receipt = ContentBlock::tool_result("m", r#"{"delivered": true}"#, false);
            history[2] = Message::user(vec![receipt]);
            let (_, sent) = heard(Trust::Friend, &history);
            assert!(
                sent.contains("[you sent a file here]") && sent.contains(text),
                "{sent}"
            );
            assert!(
                !sent.contains("SECRET") && !sent.contains("LAST WORDS"),
                "{sent}"
            );
        }
    }

    #[test]
    fn a_turn_without_a_reply_address_answers_the_chat_its_session_names() {
        let mut req = crate::TurnRequest::new("chat:orchard", "approve");
        let room = room_of(&req).unwrap();
        assert_eq!((&*room.sense, &*room.conversation_id), ("chat", "orchard"));
        let asked_in = ReplyTo {
            message_id: Some("m1".into()),
            ..room
        };
        req.reply_to = Some(asked_in.clone());
        assert_eq!(room_of(&req), Some(asked_in));
        assert_eq!(room_of(&crate::TurnRequest::new("owner", "approve")), None);
    }

    #[test]
    fn a_turn_no_higher_than_the_viewer_stays_whole_and_an_unmarked_one_does_not() {
        let friend = turn("Friend (saved)", "Apples?", None);
        for viewer in [Trust::Friend, Trust::Own, Trust::Family] {
            assert_eq!(heard(viewer, &friend).0, friend);
        }
        let family = turn("Family (saved)", "Plums?", None);
        let both = [family.clone(), friend.clone()].concat();
        let (kept, _) = heard(Trust::Friend, &both);
        assert_eq!(kept[family.len()..], friend);
        // The turn's own messages are never cut, and nor is anything for the agent itself.
        assert_eq!(
            *heard_by(Trust::Friend, None, &both, 0, &TakenSends::default()),
            both
        );
        assert_eq!(heard(Trust::Own, &both).0, both);
        let unmarked = [
            Message::user_text("Hi"),
            Message::user(vec![ContentBlock::tool_result("old", "FOUND", false)]),
            Message::assistant_text(ouro_core::SILENT_REPLY),
            Message::assistant_text("[you sent this via the app] Hello").with_proactive_outbound(),
        ];
        let (kept, sent) = heard(Trust::Friend, &unmarked);
        assert!(
            sent.contains("Hi") && sent.contains("Hello") && !sent.contains("FOUND"),
            "{sent}"
        );
        assert_eq!(kept.iter().filter(|m| m.removed.is_some()).count(), 2);
    }

    #[test]
    fn a_chats_recorded_trust_counts_the_notes_left_in_it() {
        let mut history = turn("Friend (saved)", "Apples?", None);
        assert_eq!(recorded_trust(&history), Some(Trust::Friend));
        for (id, held) in [
            ("note:helper:1", Trust::Friend),
            ("unsaved:1", Trust::Friend),
            ("unsaved:family:1", Trust::Family),
        ] {
            history.push(Message::user_text("a note").with_id(id));
            assert_eq!(recorded_trust(&history), Some(held), "{id}");
        }
    }

    #[test]
    fn a_note_belongs_to_whoever_it_is_about_and_not_to_the_turn_before_it() {
        for before in ["Friend (saved)", "Family (saved)"] {
            let mut history = turn(before, "Apples?", None);
            for (id, text) in [
                (
                    "note:helper:1",
                    "[from your own session helper at now] SAM KNOWS",
                ),
                (
                    "unsaved:friend:1",
                    "[an earlier turn here ended at now] OF A FRIEND",
                ),
                (
                    "unsaved:family:1",
                    "[an earlier turn here ended at now] OF FAMILY",
                ),
                (
                    "unsaved:1",
                    "[an earlier turn here ended at now] OF SOMEONE",
                ),
            ] {
                history.push(Message::user_text(text).with_id(id));
            }
            let (kept, sent) = heard(Trust::Friend, &history);
            assert_eq!(kept.len(), history.len());
            assert!(
                sent.contains("SAM KNOWS") && sent.contains("OF A FRIEND"),
                "{sent}"
            );
            assert!(
                !sent.contains("OF FAMILY") && !sent.contains("OF SOMEONE"),
                "{sent}"
            );
        }
    }

    #[test]
    fn their_words_are_every_message_since_the_last_look_and_only_theirs() {
        let look = ouro_core::waiting::look_again("Robin", &["old".into()], None);
        let result = |more: &[&str]| {
            let mut blocks = vec![ContentBlock::tool_result("a", "a file says hi", false)];
            blocks.extend(more.iter().copied().map(ContentBlock::text));
            Message::user(blocks)
        };
        let asked = "[message m1]\nIs the van\nback?\n[message m2]\nand milk?";
        let mut history = turn("Family (saved)", asked, None);
        history[0].id = Some("turn:k".into());
        history.push(result(&["Kit is here too"]));
        history.push(Message::user_text(CONTINUE_PROMPT));
        let all = [
            "Is the van back? and milk?",
            "and pears?",
            "Kit is here too",
        ];
        assert_eq!(their_words(&history, "k"), all);
        assert!(their_words(&history, "unknown").is_empty());

        // Beside a look, only what came after it is new, whichever turn it came in.
        history.push(result(&["before", &look, "and Marek?"]));
        assert_eq!(their_words(&history, "k"), ["and Marek?"]);
        history.push(Message::user(vec![
            ContentBlock::text(ouro_core::waiting::NOT_SENT),
            ContentBlock::text(&look),
        ]));
        assert!(their_words(&history, "k").is_empty());
        // A heart asks nothing.
        history.push(Message::user_text("[reaction :heart: to message m1]"));
        assert!(their_words(&history, "k").is_empty());
        history.push(Message::user_text("You there?"));
        assert_eq!(their_words(&history, "k"), ["You there?"]);
        // A look that goes on after a restart quotes what it did before, and not what came since.
        history.push(Message::user_text(format!("{GO_ON}.]\n\n{look}")));
        assert_eq!(their_words(&history, "k"), ["You there?"]);
    }

    #[test]
    fn a_failed_report_leaves_it_unreported_and_a_reused_id_marks_only_the_later_call() {
        let use_tool = |id: &str, name: &str, input: serde_json::Value| {
            Message::assistant(vec![ContentBlock::tool_use(id, name, input)])
        };
        let result = |id: &str, error| {
            Message::user(vec![ContentBlock::tool_result(id, "what it said", error)])
        };
        let mut history = vec![Message::user_text("Apples?")];
        history[0].id = Some("turn:k".into());
        assert_eq!(unreported(&history, "k"), None);

        history.push(use_tool("a", "count", json!({})));
        history.push(result("a", false));
        assert_eq!(unreported(&history, "k"), Some(vec![]));
        history.push(use_tool("a", "peek", json!({})));
        history.push(result("a", true));
        assert_eq!(unreported(&history, "k"), Some(vec!["`peek`".into()]));

        let about = json!({"component": "tool:peek"});
        history.push(use_tool("r", "report_friction", about.clone()));
        history.push(result("r", true));
        assert!(unreported(&history, "k").is_some());
        history.push(use_tool("s", "report_friction", json!({"check": "x"})));
        history.push(result("s", false));
        assert!(unreported(&history, "k").is_some());
        history.push(use_tool("t", "report_friction", about));
        history.push(result("t", false));
        assert_eq!(unreported(&history, "k"), None);

        // What fails after a report still needs one, but a call the harness stopped didn't fail.
        let stopped = "skipped: new guidance arrived before this ran";
        history.push(use_tool("u", "shell", json!({})));
        history.push(Message::user(vec![ContentBlock::tool_result(
            "u", stopped, true,
        )]));
        assert_eq!(unreported(&history, "k"), None);
        history.push(use_tool("v", "count", json!({})));
        history.push(result("v", true));
        assert_eq!(unreported(&history, "k"), Some(vec!["`count`".into()]));
    }

    #[test]
    fn harness_notes_stay_with_their_turn() {
        let mut history = turn("Family (saved)", "Apples?", None);
        history.push(Message::user_text(ouro_core::waiting::NOT_SENT));
        history.push(Message::assistant_text(ouro_core::SILENT_REPLY));
        for start in ouro_sense_host::host::CARRY_ON {
            history.push(Message::user_text(format!("{start}Run `PRUNE`.]")));
        }
        let [start, end] = HANDED_BACK;
        history.push(Message::user_text(format!(
            "{start} It made these calls: PRUNE. {end}\n[Sent a minute ago]\nPears?"
        )));
        let (_, sent) = heard(Trust::Friend, &history);
        assert!(
            sent.contains("Apples?") && sent.contains("Pears?"),
            "{sent}"
        );
        assert!(
            !sent.contains("LAST WORDS") && !sent.contains("PRUNE"),
            "{sent}"
        );
    }

    #[test]
    fn a_name_calls_on_somebody_unless_it_is_only_talked_about() {
        for text in [
            "Pip what’s the time?",
            "Pip is Nora coming?",
            "Pip any ideas for dinner?",
            "Pip... can you check?",
            "Pip can you add oat milk to the list",
            "Pip remind me at 5",
            "Pip and Kit, are you both free at 5?",
            "Pip my dad's back in hospital",
            "you're a star Pip",
            "and me. so Pip, what's the count?",
            "Kit thinks it was 340. Pip?",
            "a pipe froze\nPip can you call someone?",
            "which one, @pip",
        ] {
            assert!(call(text, "Pip") > Call::No, "{text}");
        }
        for text in [
            "Pip told me he comes at 10",
            "I asked Pip to book it",
            "Pip booked it in ten seconds",
            "Pip can do it",
            "Pip's list is good",
            "this morning Pip said it was off, right?",
            "Kit, is it ok Pip comes too?",
            "did you see Nora, Pip, and Sam?",
            "who booked it? Pip.",
            "Kit, ask Pip what the total was",
            "did you ask Pip",
            "a pipe froze",
        ] {
            assert_eq!(call(text, "Pip"), Call::No, "{text}");
        }
        assert_eq!(call("ok will do", "Will"), Call::No);
        assert_eq!(call("Will someone help?", "Will"), Call::No);
        assert_eq!(call("Will, can you help?", "Will Hart"), Call::Sure);
    }

    #[test]
    fn a_message_goes_to_the_agent_on_a_possible_call_and_to_others_only_on_a_sure_one() {
        for (text, to) in [
            ("Can you text Nora?", None),
            ("please call Nora", None),
            ("Kit can you remind Pip?", Some("Kit")),
            ("Kit, have you seen Pip?", Some("Kit")),
            (
                "Nora is vegetarian, can you find somewhere that works?",
                None,
            ),
            ("Kit lands at 6, can you book a cab?", None),
            ("Kit, Pip is down again, can you restart it?", Some("Kit")),
            (
                "Kit, Pip keeps double-booking us, can you look?",
                Some("Kit"),
            ),
            ("Hey Pip got a minute?", Some("you")),
            ("Hey Pip just checking, did you book it?", Some("you")),
            ("Hi Pip here is the list, can you order it?", Some("you")),
            ("Mark can you send the deck?", Some("Mark")),
            ("Pip and I are at the door, are you coming Kit?", None),
            ("Pip and Kit, are you both free?", Some("you")),
            ("what do you think Pip?", Some("you")),
            ("Kit what time is it?", Some("Kit")),
            ("Pip lands at 5", Some("you")),
            ("Thanks Kit! Pip remind me at 5", Some("Kit")),
            ("Thanks Kit. Pip is the table booked?", Some("you")),
            ("Kit, sounds good\nPip book the table for 8", Some("Kit")),
            (
                "Pip keeps double-booking us. Kit, can you look?",
                Some("Kit"),
            ),
            ("Thanks! Can you add Nora?", None),
            ("Sorry, can you help Kit?", None),
            ("If you're free can you help Kit?", None),
            (
                "Kit and Nora are both vegetarian, can you find a place?",
                None,
            ),
            ("Nora and Kit want you to pick a place", None),
            ("Nora is there already, can you book a cab?", None),
            ("Kit did it last time, can you do it this time?", None),
            ("Kit, Pip did that wrong, can you fix it?", Some("Kit")),
            ("you're a star Kit", Some("Kit")),
            ("what time is it Pip?", Some("you")),
            ("any ideas Pip?", Some("you")),
            ("Thanks Kit! What do you think Pip?", Some("you")),
            ("Can you book it Pip? Thanks Kit!", Some("you")),
            ("Kit and Pip, can you both come at 5?", Some("you")),
            (
                "Pip is it tonight, or tomorrow? Kit, can you drive?",
                Some("you"),
            ),
            (
                "Pip is there a table at 7.30? Kit, can you drive?",
                Some("you"),
            ),
            ("Kit, can you fix it? Pip keeps crashing", Some("Kit")),
            ("Kit, can you feed Pip?", Some("Kit")),
            ("Kit can you feed Pip?", Some("Kit")),
            ("what can you do Pip?", Some("you")),
            ("Kit, check and confirm the table?", Some("Kit")),
            ("Thanks Nora! Pip book it. Kit, can you drive?", Some("Kit")),
            (
                "Thanks Kit! Pip the sink leaks. Can you call someone? A pipe burst",
                Some("you"),
            ),
            (
                "Thanks Kit! Pip I need a table for 8. Can you book it?",
                Some("you"),
            ),
            (
                "Kit, sounds good\nPip book the table for 8. Is that ok?",
                Some("you"),
            ),
            (
                "Nora, Kit and I are vegetarian, can you find a place?",
                None,
            ),
            ("Coming: Nora, Kit and me. Can you book a table?", None),
            ("Have you met Pip?", None),
            ("Did you thank Pip?", None),
            ("@Kit did @Pip book it?", Some("Kit")),
            ("Did @Pip book it Kit?", None),
            ("Can @Pip book it?", Some("you")),
            ("Has everyone paid? Pip, can you check?", Some("you")),
            ("Has everyone paid? Kit, can you check?", Some("Kit")),
            ("Not sure what time it is. @Pip can you check?", Some("you")),
            ("What was that place called, Pip?", Some("you")),
            ("What was that place called Pip?", Some("you")),
            ("Who has paid, Pip?", Some("you")),
            ("Not sure what time it is, @Pip can you check?", Some("you")),
            ("Not sure what time it is @Pip can you check?", Some("you")),
            (
                "No idea where it is 😅 @Pip can you look it up?",
                Some("you"),
            ),
            ("No idea where it is, @Pip any ideas?", Some("you")),
            ("No idea who that is @Pip, can you check?", Some("you")),
            ("Who have you invited @Pip?", Some("you")),
            ("Who have you invited Pip?", Some("you")),
        ] {
            let others = ["Nora Field", "Kit", "Mark"].into_iter();
            let to_first = whom(text, "Pip", others);
            assert_eq!(to_first, to, "{text}");
        }
    }

    #[test]
    fn a_message_that_may_call_on_the_agent_as_well_says_so() {
        for (text, or) in [
            ("Thanks Kit! Pip remind me at 5", Some("Kit")),
            ("Pip remind me at 5. Thanks Kit!", Some("Kit")),
            ("Thanks Kit! Remind me at 5 please Pip", Some("Kit")),
            ("Thanks Kit! Can you book it Pip?", Some("Kit")),
            ("Kit and Pip, can you both come at 5?", Some("Kit")),
            ("Kit, can you fix it? Pip keeps crashing", Some("Kit")),
            ("Kit, can you feed Pip?", None),
            ("Kit, ask Pip what the total was", None),
            ("Pip remind me at 5", None),
            ("Pip can you feed Kit?", None),
            ("@Pip can you add @Kit to the invite?", None),
            ("Pip, can you remind @Kit at 5?", None),
            ("Pip, never mind. Kit, can you book it?", Some("Kit")),
            ("Kit, can you ask @Pip to book it?", Some("Kit")),
            ("Thanks Pip, Kit can you drive?", Some("Kit")),
            ("Thanks Pip! Kit is there any milk left?", Some("Kit")),
            ("Thanks Nora! Pip book it. Kit, can you drive?", Some("Kit")),
            ("Pip and Kit, are you both free?", None),
            ("Thanks Pip! Kit, can you drive?", Some("Kit")),
            ("Pip keeps crashing, can you fix it Kit?", Some("Kit")),
            ("Can you fix it Kit? Pip keeps crashing", Some("Kit")),
            ("Thanks Pip! Can you book it Kit?", Some("Kit")),
            ("Hey Pip. What do you think Kit?", Some("Kit")),
            ("Pip, can you book it? Kit lands at 5", None),
            (
                "Kit, any idea where it is? @Pip can you look it up?",
                Some("Kit"),
            ),
            (
                "Kit, not sure what time it is, @Pip can you check?",
                Some("Kit"),
            ),
            (
                "Kit, has the deposit been paid? Pip, can you check?",
                Some("Kit"),
            ),
        ] {
            let others = ["Nora Field", "Kit", "Mark"].into_iter();
            assert_eq!(or_you(text, "Pip", others), or, "{text}");
        }
    }
}
