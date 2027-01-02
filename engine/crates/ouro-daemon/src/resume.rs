//! Going on with a turn whose attempt was cut off: the daemon restarted, or the model failed.
//!
//! A turn's opening message carries its inbound key ([`mark`]), and history is saved before each
//! batch of calls runs and again with their results. So the next attempt of that key finds what
//! the turn already did: a turn that had replied answers with that reply, and any other goes on
//! after its last step. A call cut off while it ran is answered from its receipt when it left one,
//! and otherwise the agent is told its outcome is unknown. Only one that was putting a message in
//! another chat is made again ([`settle_sends`]).

use crate::hands::tools::{self, CutOff};
use crate::recent_exchange::evidence_of;
use crate::{Delivered, TurnRequest, declined, deliveries};
use ouro_arc::ArcStore;
use ouro_core::message::cut_off_call;
use ouro_core::policy::{ApprovalCheckpoint, ApprovalStage};
use ouro_core::turn::{
    EXPIRED_TOOL_RESULT_PREFIX, GO_ON, HOOK_BLOCKED_TOOL_RESULT_PREFIX,
    INTERRUPTED_TOOL_RESULT_PREFIX, LET_GO, SKIPPED_TOOL_RESULT_PREFIX, TurnConfig, TurnDeps,
    UNTIL_REPLIED, make_again,
};
use ouro_core::{ContentBlock, Message, Role, ToolCall, Trust};
use ouro_mind::prompt::{attach_turn_context, render_turn_context, turn_context_of};
use ouro_sense_host::host::Host;
use ouro_sense_host::relay;
use serde_json::Value;

/// The result of a call that was running when its turn was cut off, with no receipt to say how
/// it ended.
const OUTCOME_UNKNOWN: &str = "interrupted: this call was running when the turn was cut off, so \
     it may or may not have finished. If it changes anything, check whether it did before you call \
     it again.";

/// The result of a call of `tool` that had not begun when its step was cut off.
pub(crate) fn never_began(tool: &str) -> String {
    format!(
        "`{tool}` did not run: the daemon restarted before its turn came. Call it again if you still want it."
    )
}

/// Added to [`never_began`] for a message with files.
const LOOK_AT_ITS_FILES: &str =
    " Nothing of it is in that chat. Look at its files first: they may have changed since.";

/// Which of `calls`, in the order they run, can't have begun when their step was cut off: those that
/// change something, after a wait for a sub-agent that hadn't ended. Such a call runs alone once all
/// before it have ended. A missing result alone says less, since keeping one can fail, so any other
/// call may have begun.
fn not_begun(
    calls: &[(&str, &str, &serde_json::Value)],
    kept: &[ContentBlock],
    is_read: impl Fn(&str) -> bool,
) -> Vec<bool> {
    let ended = |id: &str| {
        (kept.iter())
            .any(|b| matches!(b, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == id))
    };
    let cut = calls.iter().position(|(id, ..)| !ended(id));
    let waits = cut.filter(|at| calls[*at].1 == WAIT);
    // One that ended after it shows that only its result is missing.
    let waits = waits.filter(|at| !calls[*at..].iter().any(|(id, ..)| ended(id)));
    let behind =
        |(at, call): (usize, &(&str, &str, _))| waits.is_some_and(|w| at > w) && !is_read(call.1);
    calls.iter().enumerate().map(behind).collect()
}

const WAIT: &str = "subagent_wait";

const MARK: &str = ouro_core::effort::TURN_MARK;
const NOTE_MARK: &str = "note:";
pub(crate) const REFUSED: &str = "model refused the turn";
const CLOSED: &str = "You opened this message by its id earlier. What it said isn't kept \
     here, in case a model refuses it. Make the same call to read it again.";
pub(crate) use ouro_core::effort::ANSWERED_LATER;

/// A refusal can hide a whole span, including messages with no id. Use the full projection
/// for affected histories and for notes, which have independent receipt rules.
pub(crate) fn needs_projection(store: &ArcStore, ids: &[String]) -> ouro_arc::Result<bool> {
    if ids.iter().any(|id| id.starts_with(NOTE_MARK)) {
        return Ok(true);
    }
    let keys: Vec<_> = ids.iter().filter_map(|id| id.strip_prefix(MARK)).collect();
    Ok(!store.refused_keys(&keys)?.is_empty())
}

pub(crate) fn needs_journal(message: &Message) -> bool {
    turn_key(message).is_some() || is_note(message)
}

/// Whether `message` is a note left for the agent, which has a receipt of its own.
pub(crate) fn is_note(message: &Message) -> bool {
    (message.id.as_deref()).is_some_and(|id| id.starts_with(NOTE_MARK))
}

/// Checkpoints can predate the refusal. Project the journal's decision on every read,
/// rather than relying on a second, fallible history write. A later attempt may follow
/// unrelated turns in the same session, so each opening starts a new span.
pub(crate) fn hide_refused(store: &ArcStore, history: &mut [Message]) -> ouro_arc::Result<()> {
    let keys: Vec<_> = history.iter().filter_map(turn_key).collect();
    let refused = store.refused_keys(&keys)?;
    let mut hidden = false;
    for message in history.iter_mut() {
        if let Some(key) = turn_key(message) {
            hidden = refused.contains(key);
        }
        let suppress = match message.id.as_deref() {
            Some(id) if id.starts_with(NOTE_MARK) => store.refused_steer_read(id)?.is_some(),
            _ => hidden && !message.proactive_outbound,
        };
        if suppress {
            message.removed = Some(REFUSED.into());
        }
    }
    close_opened(history);
    Ok(())
}

/// Puts a note where each refused turn began, so the agent knows that something was there, and the
/// one that stands in for declined turns where those ended. Leaves every message in its place. The
/// note of a refused turn says only what its messages say. A guest's request has already lost what
/// isn't a guest's ([`crate::recent_exchange::heard_by`]), and a turn that no longer says when it
/// was gets no note.
pub(crate) fn note_refused(messages: &mut [Message]) {
    let refused = |m: &Message| m.removed.as_deref() == Some(REFUSED);
    let mut notes = Vec::new();
    let mut at = 0;
    while at < messages.len() {
        let opening = &messages[at];
        let Some(evidence) = turn_context_of(opening).filter(|_| refused(opening)) else {
            at += 1;
            continue;
        };
        // A turn that went on after a restart opens again under its key.
        let same = |m: &Message| {
            turn_context_of(m).is_none()
                || turn_key(m).is_some() && turn_key(m) == turn_key(opening)
        };
        let len = (messages[at + 1..].iter())
            .take_while(|m| refused(m) && same(m))
            .count();
        let end = at + 1 + len;
        notes.push((at, refused_note(evidence, &messages[at..end])));
        at = end;
    }
    for (at, note) in notes {
        messages[at] = Message::user_text(note);
    }
    for message in messages {
        if let Some(note) = declined::note_in(message).map(str::to_string) {
            *message = Message::user_text(note);
        }
    }
}

/// Whether a model is sent a note in the place of `message`'s turn: it was refused, or the
/// note of a declined one stands in for it.
pub(crate) fn left_out(message: &Message) -> bool {
    let removed = message.removed.as_deref();
    removed == Some(REFUSED) || declined::stands_for(removed)
}

fn refused_note(evidence: &str, turn: &[Message]) -> String {
    let (at, who, _) = evidence_of(evidence);
    let alone = evidence
        .lines()
        .any(|line| matches!(line, "sense: scheduler" | "sense: habit"));
    let what = match who {
        Some(who) => format!("{who}'s message"),
        None if alone => "a task of yours, with nobody writing".into(),
        None => "a message".into(),
    };
    let at = at.map_or_else(String::new, |at| {
        format!(", at {}", crate::format_utc_iso8601(at))
    });
    let mut note = format!(
        "[A turn of yours was here, on {what}{at}. A model refused it, so it ended early, and its \
         words are left out because they could get this turn refused too."
    );
    if !alone {
        note += " It may still be waiting for an answer.";
    }
    note += &what_stands(" It had called", turn);
    note + " Nothing is lost: `peek_session`, if this turn has it, lists this as `refused` in this \
            session, and with the same `session` and `message` set to its `id` opens what was \
            written.]"
}

const UNKNOWN: &str = "(not known to have finished)";

/// What the tools that `messages` called did, after `says`, for a note that hides the messages.
/// Empty when they called none.
pub(crate) fn what_stands(says: &str, messages: &[Message]) -> String {
    let ran = tools_run(messages);
    if ran.is_empty() {
        return String::new();
    }
    let mut stands = format!("{says}: {}. What finished still stands.", ran.join(", "));
    if ran.iter().any(|call| call.ends_with(UNKNOWN)) {
        stands += " Look whether an unknown one went through before you do it again.";
    }
    stands
}

/// The tools `turn` called, by name, and how each call ended. Arguments may be what was refused.
fn tools_run(turn: &[Message]) -> Vec<String> {
    let mut calls: Vec<(&str, &str, Option<&str>)> = Vec::new();
    for block in turn.iter().flat_map(|m| &m.content) {
        match block {
            ContentBlock::ToolUse { id, name, .. } => calls.push((id, name, None)),
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } => {
                let starts = |prefix: &str| *is_error && content.starts_with(prefix);
                let waited = calls.iter().any(|(id, name, how)| {
                    id == tool_use_id && how.is_none() && *is_error && *content == never_began(name)
                });
                let ended = if waited
                    || starts(SKIPPED_TOOL_RESULT_PREFIX)
                    || starts(EXPIRED_TOOL_RESULT_PREFIX)
                {
                    "(not run)"
                // A hook can say no after the call has run.
                } else if starts(INTERRUPTED_TOOL_RESULT_PREFIX)
                    || starts(HOOK_BLOCKED_TOOL_RESULT_PREFIX)
                {
                    UNKNOWN
                } else if *is_error {
                    "(failed)"
                } else {
                    "(finished)"
                };
                // Calls can share an id. Their results come in the order they were made.
                let call =
                    (calls.iter_mut()).find(|(id, _, how)| id == tool_use_id && how.is_none());
                if let Some((.., how)) = call {
                    *how = Some(ended);
                }
            }
            _ => {}
        }
    }
    let mut ran: Vec<String> = Vec::new();
    for (_, name, how) in calls {
        let call = format!("{name} {}", how.unwrap_or(UNKNOWN));
        if !ran.contains(&call) {
            ran.push(call);
        }
    }
    ran
}

/// A message the agent opened by its id was for that turn. Left in, the words of a refused one
/// could get every later turn of the chat refused. Goes by the call, because a hook can rewrite
/// what the result says.
fn close_opened(history: &mut [Message]) {
    let mut opened: Vec<String> = Vec::new();
    for message in history {
        if message.role == Role::Assistant {
            opened = message
                .tool_uses()
                .into_iter()
                .filter(|(_, name, input)| {
                    *name == "peek_session"
                        && input["message"]
                            .as_str()
                            .is_some_and(|id| !id.trim().is_empty())
                })
                .map(|(id, ..)| id.to_owned())
                .collect();
        }
        for block in &mut message.content {
            if let ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error: false,
                ..
            } = block
                && opened.contains(tool_use_id)
            {
                *content = CLOSED.into();
            }
        }
    }
}

pub(crate) fn turn_key(message: &Message) -> Option<&str> {
    message.id.as_deref()?.strip_prefix(MARK)
}

/// The pending file can be gone by the next attempt. Recover only the IDs
/// checkpointed with this turn, even if another turn ran between attempts.
pub(crate) fn restore_read_notes(history: &[Message], key: &str, cancel: &ouro_core::CancelToken) {
    let mut own = false;
    for message in history {
        if let Some(opening) = turn_key(message) {
            own = opening == key;
        }
        if own {
            for id in &message.read_notes {
                cancel.read_note(id);
            }
        }
    }
}

/// How long turn `key`'s person had waited at its last saved step to say.
pub(crate) fn waited(history: &[Message], key: &str) -> Option<ouro_core::waiting::Wait> {
    let (mut own, mut wait) = (false, None);
    for message in history {
        if let Some(turn) = turn_key(message) {
            own = turn == key;
        }
        wait = message.wait.filter(|_| own).or(wait);
    }
    wait
}

/// Whether the call `id` of `tool` was skipped or held, or its turn never came, as `results` say.
fn never_ran(results: &Message, id: &str, tool: &str) -> bool {
    results.content.iter().any(|b| matches!(b, ContentBlock::ToolResult { tool_use_id, content, is_error: true, .. }
        if tool_use_id == id && (content.starts_with(SKIPPED_TOOL_RESULT_PREFIX) || content.starts_with(&never_began(tool)))))
}

/// Counts the calls turn `key` already made whose number matters: its messages, and its calls of
/// MCP tools, so buying the same thing again on purpose is another order after a restart too. One
/// that was cut off keeps its number for the next try, unless it is an iMessage. A call that was skipped or held,
/// or whose turn never came, never ran, so it had no number.
pub(crate) fn restore_calls(history: &[Message], key: &str, cfg: &ouro_core::turn::TurnConfig) {
    let Some(cause) = &cfg.cause else { return };
    let mut own = false;
    for (at, message) in history.iter().enumerate() {
        if let Some(turn) = turn_key(message) {
            own = turn == key;
        }
        if own && !message.proactive_outbound {
            let result = |id: &str| {
                let mut results = history.get(at + 1).into_iter().flat_map(|m| &m.content);
                results.find_map(|b| match b {
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        ..
                    } if tool_use_id == id => Some(content.as_str()),
                    _ => None,
                })
            };
            for (id, name, input) in message.tool_uses() {
                let imessage = name == "send_message"
                    && input["sense"]
                        .as_str()
                        .is_some_and(|s| s.trim() == "imessage");
                let result = result(id);
                let ended = result.is_some_and(|text| text != OUTCOME_UNKNOWN);
                let never_ran = (history.get(at + 1)).is_some_and(|m| never_ran(m, id, name));
                let counts = name == "send_message" || name.starts_with("mcp__");
                if !never_ran && (imessage || (counts && ended)) {
                    cause.remember_call(name, input);
                }
            }
        }
    }
}

/// `message` as the opening message of turn `key`.
pub(crate) fn mark(message: Message, key: &str) -> Message {
    Message {
        id: Some(format!("{MARK}{key}")),
        ..message
    }
}

/// Where turn `key`'s messages start in `history`, where its latest attempt starts, and where
/// they end.
pub(crate) fn span(history: &[Message], key: &str) -> Option<(usize, usize, usize)> {
    let marked = |m: &Message| Some(turn_key(m)? == key);
    let start = history.iter().position(|m| marked(m) == Some(true))?;
    let latest = history.iter().rposition(|m| marked(m) == Some(true))?;
    let later = history
        .iter()
        .skip(latest)
        .position(|m| marked(m) == Some(false));
    Some((start, latest, later.map_or(history.len(), |n| latest + n)))
}

/// The key of the turn that made `call`. One not saved yet is of the last turn there.
pub(crate) fn asked_in<'h>(history: &'h [Message], call: &str) -> Option<&'h str> {
    let made = |m: &Message| m.tool_uses().iter().any(|c| c.0 == call);
    let end = history.iter().rposition(made).unwrap_or(history.len());
    history[..end].iter().rev().find_map(turn_key)
}

/// Turn `key`'s messages from every attempt, without the turns that ran in between.
pub(crate) fn every_attempt(history: &[Message], key: &str) -> Vec<Message> {
    let mut own = false;
    let of_turn = history.iter().filter(|m| {
        own = turn_key(m).map_or(own, |turn| turn == key);
        own
    });
    of_turn.cloned().collect()
}

/// The last message of turn `key`'s latest attempt that is its own.
fn last_step<'h>(req: &TurnRequest, key: &str, history: &'h [Message]) -> Option<&'h Message> {
    // A clean turn leaves its earlier steps out ([`find`]).
    let (_, latest, end) = span(history, key).filter(|_| !req.clean_context)?;
    let own = |m: &&Message| !m.proactive_outbound;
    history[latest + 1..end].iter().rev().find(own)
}

/// The id and tool of each call in the step turn `key` was cut off in, in order.
pub(crate) fn cut_calls(
    req: &TurnRequest,
    key: &str,
    history: &[Message],
) -> Vec<(String, String)> {
    let calls = last_step(req, key, history).map(Message::tool_uses_in_execution_order);
    let ids = calls.into_iter().flatten();
    ids.map(|(id, name, _)| (id.into(), name.into())).collect()
}

/// Whether a kept `result` is of a call that didn't get to its end, a command stopped with the
/// daemon that ran it among them.
fn was_cut_off(result: &str) -> bool {
    let result = ouro_core::outside::unmarked(result);
    let ended = serde_json::from_str::<serde_json::Value>(result);
    result.starts_with("interrupted:") || ended.is_ok_and(|ended| ended["cancelled"] == true)
}

/// The ids of the calls of turn `key` that have a result in `history`.
pub(crate) fn results_of(history: &[Message], key: &str) -> Vec<String> {
    let blocks = own(history, key).flat_map(|m| &m.content);
    let ids = blocks.filter_map(|b| match b {
        ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
        _ => None,
    });
    ids.collect()
}

/// Only the interrupted step's own send can keep this turn waiting. A previous
/// turn with the same call id or a different session must not delay it.
pub(crate) fn interrupted_sends(
    store: &ArcStore,
    req: &TurnRequest,
    history: &[Message],
) -> ouro_arc::Result<Vec<String>> {
    let Some(key) = req.inbound_key.as_deref() else {
        return Ok(Vec::new());
    };
    let Some(last) = last_step(req, key, history) else {
        return Ok(Vec::new());
    };
    let Some(step) = last.id.as_deref() else {
        return Ok(Vec::new());
    };
    let mut pending = Vec::new();
    for (id, name, input) in last.tool_uses() {
        if name == "send_message"
            && let Some(send) = tools::bound_send(store, &req.session, key, step, id, input)?
        {
            pending.push(send);
        }
    }
    Ok(pending)
}

/// What turn `key` delivered with `send_message`, read from the saved history (a turn that
/// failed keeps every step it finished).
pub(crate) fn delivered(history: &[Message], key: &str) -> Vec<Delivered> {
    let sent = delivered_by(history, |turn| turn == key);
    sent.into_iter().map(|(_, d)| d).collect()
}

/// What every try at the message `message` delivered with `send_message`, whichever build ran it,
/// each with the key of the turn that sent it.
pub(crate) fn delivered_about(history: &[Message], message: &str) -> Vec<(String, Delivered)> {
    delivered_by(history, |turn| ouro_arc::answers(turn) == message)
}

fn delivered_by(mut history: &[Message], ours: impl Fn(&str) -> bool) -> Vec<(String, Delivered)> {
    let mut sent = Vec::new();
    let next = |m: &Message| turn_key(m).filter(|key| ours(key)).map(str::to_string);
    while let Some((start, key)) =
        (history.iter().enumerate()).find_map(|(i, m)| Some((i, next(m)?)))
    {
        let this = &history[start..];
        let end = this
            .iter()
            .skip(1)
            .position(|m| turn_key(m).is_some())
            .map_or(this.len(), |i| i + 1);
        sent.extend((deliveries(&this[..end]).into_iter()).map(|d| (key.clone(), d)));
        history = &this[end..];
    }
    sent
}

/// Turn `key`'s own messages from all its attempts, without what another turn wrote between them.
pub(crate) fn own<'h>(history: &'h [Message], key: &str) -> impl Iterator<Item = &'h Message> {
    let mut own = false;
    history.iter().filter(move |message| {
        if let Some(turn) = turn_key(message) {
            own = turn == key;
        }
        own
    })
}

/// Everything the agent said in turn `key`, words before a tool call or an approval included, read
/// from `history`. Another turn may have run between two of its attempts, or while it waited for an
/// approval; `own_from` is where only its own messages come. A reply the output limit cut reads on
/// as the person got it.
pub(crate) fn said(history: &[Message], key: &str, own_from: usize) -> String {
    let (mut own, mut cut) = (false, false);
    let mut said: Vec<String> = Vec::new();
    for (at, message) in history.iter().enumerate() {
        if let Some(turn) = turn_key(message) {
            own = turn == key;
        }
        if at < own_from && !own || message.proactive_outbound || message.removed.is_some() {
            continue;
        }
        if message.role == Role::User {
            cut |= message.content.iter().any(|b| {
                matches!(b, ContentBlock::Text { text, .. }
                    if text.starts_with(ouro_core::turn::CONTINUE_PROMPT))
            });
            continue;
        }
        let text = message.text();
        if text.trim().is_empty() || ouro_core::is_silent_reply(&text) {
            continue;
        }
        match said.last_mut().filter(|_| std::mem::take(&mut cut)) {
            Some(start) => start.push_str(&text),
            None => said.push(text),
        }
    }
    let said: Vec<&str> = said.iter().map(|text| text.trim()).collect();
    said.join("\n\n")
}

/// `history` with what the step `waiting` stopped had finished by then, which only the checkpoint
/// holds until the turn goes on.
pub(crate) fn with_cut_step(history: &[Message], waiting: &ApprovalCheckpoint) -> Vec<Message> {
    let mut history = history.to_vec();
    let calls = |m: &Message| m.tool_uses().iter().any(|c| c.0 == waiting.tool_call.id);
    let step = |m: &Message| m.id.is_some() && m.id == waiting.assistant_message_id;
    let result = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { .. });
    let at = history.iter().rposition(step);
    if let Some(at) = at.or_else(|| history.iter().rposition(calls))
        && !(history.get(at + 1)).is_some_and(|m| m.content.iter().any(result))
    {
        history.insert(at + 1, Message::user(waiting.completed.clone()));
    }
    history
}

/// Opens the list of files the steps before a cut changed.
const CHANGED: &str = "Files those steps changed. Read one again before you change it, so you build on what is there:";

/// The files that `steps` wrote with the file tools, each once, in order. What a shell command
/// changed isn't known.
fn changed_files(steps: &[Message]) -> Vec<&str> {
    let failed = |call: &str| {
        steps.iter().flat_map(|m| &m.content).any(|b| {
            matches!(b, ContentBlock::ToolResult { tool_use_id, is_error: true, .. }
                if tool_use_id == call)
        })
    };
    let mut changed = Vec::new();
    for (id, name, input) in steps.iter().flat_map(Message::tool_uses) {
        let paths = match name {
            "write_file" | "append_file" | "edit_file" => {
                input["path"].as_str().into_iter().collect()
            }
            "apply_patch" => patched(input["patch"].as_str().unwrap_or_default()),
            _ => Vec::new(),
        };
        for path in paths {
            if !changed.contains(&path) && !failed(id) {
                changed.push(path);
            }
        }
    }
    changed
}

/// The files `patch` names, in either form `apply_patch` takes.
fn patched(patch: &str) -> Vec<&str> {
    let heads = [
        "*** Add File:",
        "*** Update File:",
        "*** Delete File:",
        "*** Move to:",
        "+++ b/",
    ];
    let lines = patch.lines();
    lines
        .filter_map(|line| heads.iter().find_map(|head| line.strip_prefix(head)))
        .map(str::trim)
        .collect()
}

/// What a turn that goes on is told when it had left its answer to another machine.
const NOT_LEFT_ANY_MORE: &str = "If a message of yours was refused because your copy on another machine was to answer: that machine has gone quiet again, so that no longer holds. Answer them now.";

/// What a turn that goes on is told when it last ran on another version than `now_on`.
fn moved(ran_on: Option<&str>, now_on: &str) -> Option<String> {
    let before = ran_on.filter(|before| *before != now_on)?;
    // Only a release has a tag, and with it a page that lists what changed.
    let release = |tag: &str| {
        let version = semver::Version::parse(tag.strip_prefix("v2-")?).ok()?;
        (version.pre.is_empty() && version.build.is_empty()).then_some(version)
    };
    let changes = match (release(before), release(now_on)) {
        (Some(was), Some(now)) => {
            let (what, older, newer) = if was < now {
                ("what changed", before, now_on)
            } else {
                ("what you no longer have", now_on, before)
            };
            format!(
                " https://github.com/ourostack/ouroboros/compare/{older}...{newer} lists {what}."
            )
        }
        _ => String::new(),
    };
    Some(format!(
        "[You moved from ouro-v2 {before} to {now_on} while this turn was under way. Your tools may work differently from how they did earlier in it.{changes}]"
    ))
}

/// Where in `history` the step that `waiting` stopped is.
pub(crate) fn asked_at(history: &[Message], waiting: &ApprovalCheckpoint) -> Option<usize> {
    let id = waiting.assistant_message_id.as_deref()?;
    history
        .iter()
        .rposition(|m| m.role == Role::Assistant && m.id.as_deref() == Some(id))
}

/// Other turns can run while a call waits for approval, and a turn only goes on from the end of
/// its history. So the step that asked moves there once it is answered, behind a note that opens
/// its turn again, and the turn reads what was said meanwhile. Only the copy in memory changes:
/// the turn saves it when it takes the answer up, and a crash before that starts over from here.
/// `trust` is for a turn whose opening is no longer on record. `ran_out` says that the time to answer
/// passed without one. `unsaved` gives what was said in the chat meanwhile that its history couldn't
/// take yet.
pub(crate) fn bring_back(
    history: &mut Vec<Message>,
    waiting: &ApprovalCheckpoint,
    trust: Trust,
    ran_out: bool,
    unsaved: impl FnOnce(&[Message]) -> Result<Vec<Message>, String>,
) -> Result<(), String> {
    let expires = matches!(
        waiting.stage,
        ApprovalStage::Pending | ApprovalStage::Expiring { .. }
    );
    if expires && ran_out {
        // An expired call is settled where it is.
        return Ok(());
    }
    let at = asked_at(history, waiting);
    let step = match at {
        Some(at) => {
            let answered = |m: &Message| {
                m.content.iter().any(|b| {
                    matches!(b, ContentBlock::ToolResult { tool_use_id, .. }
                        if *tool_use_id == waiting.tool_call.id)
                })
            };
            if history.get(at + 1).is_some_and(answered) {
                return Ok(());
            }
            let unsaved = unsaved(history)?;
            history.extend(unsaved);
            if history.len() == at + 1 {
                return Ok(());
            }
            Some(at)
        }
        // The checkpoint still holds a step that was never saved, and the turn adds it itself.
        None if waiting.assistant_message_id.is_some()
            && waiting.assistant_message.is_some()
            && matches!(
                waiting.stage,
                ApprovalStage::Pending | ApprovalStage::Executing { .. }
            )
            && history.last().is_some_and(|m| m.role == Role::Assistant) =>
        {
            None
        }
        None => return Ok(()),
    };
    let opening = step.and_then(|at| {
        let asked = &history[..=at];
        asked.get(opened(asked))
    });
    let who = opening
        .and_then(turn_context_of)
        .and_then(crate::recent_exchange::routing);
    // The note opens the turn now, so it has to say who reads the reply. A group that a guest has
    // joined since, or whose opening isn't on record, counts as one with a guest in it.
    let guest_since = (history.iter().skip(step.map_or(0, |at| at + 1))).any(|m| {
        crate::recent_exchange::opened_in_group(m)
            && (opening.is_none() || m.group_all_family != Some(true))
    });
    let audience = if guest_since {
        Some(false)
    } else {
        opening.and_then(|m| m.group_all_family)
    };
    let note = Message::user_text(format!(
        "{ANSWERED_LATER} It waits no longer: your step that called `{}` \
         follows, with what came of it. Go on from there, and mind what was said since you asked.]",
        waiting.tool_call.name
    ));
    let mut note = attach_turn_context(&note, "");
    let who =
        who.or_else(|| render_turn_context(&format!("trust: {}", crate::format_trust(trust))));
    if let Some(who) = who {
        note.content.insert(0, ContentBlock::text(who));
    }
    // Without its own opening it still can't pass for part of the turn that came before the note.
    note = match opening.and_then(turn_key) {
        Some(key) => mark(note, key),
        None => mark(note, &format!("approval:{}", waiting.id)),
    };
    note.group_all_family = audience;
    let step = step.map(|at| history.remove(at));
    history.push(note);
    history.extend(step.map(|step| Message {
        removed: None,
        ..step
    }));
    Ok(())
}

/// The messages of turn `key` in `history`, wherever it stopped and went on.
pub(crate) fn own_steps(history: &[Message], key: &str) -> Vec<Message> {
    let mut own = false;
    let mut steps = Vec::new();
    for message in history {
        if let Some(turn) = turn_key(message) {
            own = turn == key;
        }
        if own {
            steps.push(message.clone());
        }
    }
    steps
}

/// Where the turn that `history` ends in opened.
pub(crate) fn opened(history: &[Message]) -> usize {
    let opening = |m: &Message| turn_key(m).is_some();
    history.iter().rposition(opening).unwrap_or(history.len())
}

/// What an earlier attempt of a turn left.
pub(crate) enum Found {
    /// Nothing: the turn starts from its message.
    Nothing,
    /// The reply it ended with.
    Reply(String),
    /// A call that waits for a person's approval.
    Approval(Box<ApprovalCheckpoint>),
    /// Steps from `start` on. `ask` is the message that has the agent go on from them. `added` is
    /// where the results of the calls it was cut off in now are, which nothing has saved yet.
    Steps {
        start: usize,
        ask: String,
        added: Option<usize>,
    },
}

/// Whether a message somebody wrote joined turn `key`: news and what other sessions hand over join
/// it too.
fn they_joined(store: &ArcStore, key: &str) -> ouro_arc::Result<bool> {
    let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
    for joined in store.joined_to(key)? {
        let payload = store.find_payload(sql, &[&joined])?;
        if !payload.is_some_and(|p| relay::is_relay(&p["params"]["transport_meta"])) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether other turns ran in this conversation since one left off, given what follows its steps.
/// It is then told again which message it is about.
fn others_ran(since: &[Message]) -> bool {
    since.iter().any(|m| m.role == Role::User)
}

/// Whether turn `key` goes on from saved steps without being shown its message again ([`find`]).
/// `gave_way`: see [`ArcStore::gave_way`].
pub(crate) fn goes_on(history: &[Message], key: &str, gave_way: bool) -> bool {
    span(history, key).is_some_and(|(start, _, end)| {
        match ouro_core::turn::finished_reply(&history[start + 1..end]) {
            Some(_) => !gave_way,
            None => !others_ran(&history[end..]),
        }
    })
}

/// Finds what an earlier attempt of turn `key` left in `history`, answering in place the calls
/// it was cut off in. `is_read` says which tools only read, and so can run beside each other. It
/// only chooses what the agent is told of a call without a result.
pub(crate) fn find(
    store: &ArcStore,
    req: &TurnRequest,
    key: &str,
    history: &mut Vec<Message>,
    is_read: &dyn Fn(&str) -> bool,
) -> ouro_arc::Result<Found> {
    let kept = || store.kept_call_results(key);
    find_with(store, req, key, history, is_read, kept)
}

/// [`find`], with the results of the calls that had ended in the step it was cut off in from `kept`.
pub(crate) fn find_with(
    store: &ArcStore,
    req: &TurnRequest,
    key: &str,
    history: &mut Vec<Message>,
    is_read: &dyn Fn(&str) -> bool,
    kept: impl FnOnce() -> ouro_arc::Result<Vec<serde_json::Value>>,
) -> ouro_arc::Result<Found> {
    // Read by every attempt, so that none finds what was noted before an earlier one. It only
    // chooses the words, so a turn goes on without it.
    let let_go = store.take_let_go(key).unwrap_or(false);
    // A clean turn answers for a turn that failed on its own steps, so it leaves them out.
    let found = span(history, key).filter(|_| !req.clean_context);
    let Some((start, latest, mut end)) = found else {
        return Ok(Found::Nothing);
    };
    let mut added = None;
    // Whether the restart cut nothing off.
    let mut whole = let_go;
    let last = history[..end].iter().rposition(|m| !m.proactive_outbound);
    if let Some(at) = last.filter(|at| *at > latest && history[*at].has_tool_use()) {
        let calls = history[at].tool_uses_in_execution_order();
        let waiting = store.list_approvals(None)?.into_iter().find(|cp| {
            cp.session_id == req.session && calls.iter().any(|(id, ..)| *id == cp.tool_call.id)
        });
        if let Some(checkpoint) = waiting {
            return Ok(Found::Approval(Box::new(checkpoint)));
        }
        let kept = kept()?;
        let all = kept.len();
        let mut kept: Vec<ContentBlock> = kept
            .into_iter()
            .filter_map(|result| serde_json::from_value(result).ok())
            .filter(|b| matches!(b, ContentBlock::ToolResult { .. }))
            .collect();
        let of = |b: &ContentBlock, call: &str| matches!(b, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == call);
        let mut results = Vec::new();
        let mut known = true;
        // One that can't be read may be of any of them.
        let waited = match kept.len() == all {
            true => not_begun(&calls, &kept, is_read),
            false => vec![false; calls.len()],
        };
        for ((id, name, input), waited) in calls.into_iter().zip(waited) {
            // It had ended, and only a later call of its step was cut off.
            if let Some(at) = kept.iter().position(|b| of(b, id)) {
                let result = kept.remove(at);
                known &= !matches!(&result, ContentBlock::ToolResult { content, .. } if was_cut_off(content));
                results.push(result);
                continue;
            }
            let receipt = match name {
                "send_message" => tools::sent_receipt(
                    store,
                    &req.session,
                    key,
                    history[at].id.as_deref(),
                    id,
                    input,
                )?,
                "rest" => store
                    .get_side_effect(&format!("rest:{key}"))?
                    .and_then(|row| row.receipt)
                    .filter(|r| r["call_id"] == id)
                    .and_then(|r| r["result"].as_str().map(str::to_string)),
                _ => None,
            };
            results.push(match receipt {
                Some(receipt) => ContentBlock::tool_result(id, receipt, false),
                None if name == ouro_core::effort::SET_EFFORT => {
                    known = false;
                    let why = "interrupted: your effort didn't change. Call it again if you still want it to.";
                    ContentBlock::tool_result(id, why, true)
                }
                None if cut_off_call(input).is_some() => {
                    known = false;
                    let why = cut_off_call(input).unwrap_or_default();
                    ContentBlock::not_run(id, why)
                }
                None if waited => ContentBlock::not_run(id, never_began(name)),
                // The sub-agent isn't part of this turn, so its work wasn't cut off with the wait.
                None if name == WAIT => {
                    let why = "`subagent_wait` did not run to its end, because the daemon restarted. Call it again with the same id to hear where the sub-agent stands.";
                    ContentBlock::tool_result(id, why, true)
                }
                None => {
                    known = false;
                    ContentBlock::tool_result(id, OUTCOME_UNKNOWN, true)
                }
            });
        }
        history.insert(at + 1, Message::user(results));
        added = Some(at + 1);
        whole = known;
        end += 1;
    }
    let gave_way = store.gave_way(key)?;
    if let Some(reply) = ouro_core::turn::finished_reply(&history[start + 1..end]) {
        // It ended, perhaps in silence, because another machine was to answer, which has gone since.
        if gave_way {
            return Ok(Found::Nothing);
        }
        return Ok(Found::Reply(reply));
    }
    let opens = if whole { LET_GO } else { GO_ON };
    // A second look owes no reply, unless they wrote while it ran.
    let looks = ouro_core::waiting::is_look(&req.message) && !they_joined(store, key)?;
    let mut ask = format!("{opens}{}", if looks { ".]" } else { UNTIL_REPLIED });
    if gave_way {
        ask = format!("{ask}\n\n{NOT_LEFT_ANY_MORE}");
    }
    // Only this line depends on it, so a turn goes on without it when it can't be read.
    let ran_on = store.turn_ran_on(key).ok().flatten();
    if let Some(said) = moved(ran_on.as_deref(), crate::ENGINE_VERSION) {
        ask = format!("{ask}\n\n{said}");
    }
    let changed = changed_files(&history[start + 1..end]);
    if !changed.is_empty() {
        ask = format!("{ask}\n\n{CHANGED}\n{}", changed.join("\n"));
    }
    if looks {
        ask = format!("{ask}\n\n{}", req.message);
    } else if others_ran(&history[end..]) {
        ask = format!("{ask}\n\nThe message you were answering:\n{}", req.message);
    }
    Ok(Found::Steps { start, ask, added })
}

/// A `send_message` that a restart cut off, and its result when its chat has it already.
pub(crate) struct CutOffSend {
    call: ToolCall,
    said: Option<String>,
    added: usize,
}

/// The calls `history` was cut off in that were putting a message in another chat: nobody else has
/// that message, so it can't wait for the agent to guess that it is lost. Until
/// [`settle_sends`], their results in `added` ([`Found::Steps`]) say that they did not run. One
/// behind another call that may have run keeps that result: the agent decides once it knows. So does
/// one with files: nobody kept what they held.
pub(crate) fn cut_off_sends(
    host: Option<&Host>,
    cfg: &TurnConfig,
    history: &mut [Message],
    added: Option<usize>,
) -> Vec<CutOffSend> {
    let (Some(host), Some(added)) = (host, added) else {
        return Vec::new();
    };
    let cause = cfg.cause.as_deref();
    let (before, results) = history.split_at_mut(added);
    let Some(calls) = before.last() else {
        return Vec::new();
    };
    // The saved history doesn't say which of two calls alike a key belongs to. Without a cause the
    // key is the call's id, which some models use again in a later step.
    let alone = |id: &str, name: &str, input: &Value| {
        let digest = |id: &str, input: &Value| match cause {
            Some(cause) => cause.call_digest(name, input),
            None => id.to_owned(),
        };
        let this = digest(id, input);
        let alike = |calls: &Message, results: &Message| {
            let calls = calls.tool_uses().into_iter();
            let ran = calls.filter(|(id, n, _)| *n == name && !never_ran(results, id, n));
            ran.filter(|(id, _, i)| digest(id, i) == this).count()
        };
        let key = before.iter().rev().find_map(turn_key);
        let own = before.iter().position(|m| turn_key(m) == key).unwrap_or(0);
        let earlier = before[own..].windows(2).map(|m| alike(&m[0], &m[1]));
        earlier.sum::<usize>() + alike(calls, &results[0]) == 1
    };
    let mut first = true;
    let mut not_run = Vec::new();
    let mut found = Vec::new();
    for (id, name, input) in calls.tool_uses_in_execution_order() {
        let unknown = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { tool_use_id, content, .. } if tool_use_id == id && content == OUTCOME_UNKNOWN);
        let Some(at) = results[0].content.iter().position(unknown) else {
            continue;
        };
        let first = std::mem::take(&mut first);
        if name != "send_message" || !alone(id, name, input) {
            continue;
        }
        let call = ToolCall {
            id: id.into(),
            name: name.into(),
            input: input.clone(),
        };
        let Ok(Some(left)) = tools::cut_off_send(host, &cfg.session_id, cause, &call) else {
            continue;
        };
        let mut told = never_began(name);
        let (said, goes) = match left {
            CutOff::InChat(said) => (Some(said), true),
            CutOff::NotBegun => (None, first),
            CutOff::WithFiles => {
                told.push_str(LOOK_AT_ITS_FILES);
                (None, false)
            }
        };
        not_run.push((at, ContentBlock::tool_result(id, told, true)));
        if goes {
            found.push(CutOffSend { call, said, added });
        }
    }
    for (at, result) in not_run {
        results[0].content[at] = result;
    }
    found
}

/// Makes each of `sends` once more, unless its chat has it, and puts what came of it in `history`.
pub(crate) fn settle_sends(
    sends: Vec<CutOffSend>,
    host: Option<&Host>,
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut [Message],
) {
    let safe = |call: &ToolCall| {
        host.is_some_and(|host| {
            let left = tools::cut_off_send(host, &cfg.session_id, cfg.cause.as_deref(), call);
            matches!(left, Ok(Some(CutOff::NotBegun)))
        })
    };
    for CutOffSend { call, said, added } in sends {
        let result = match said {
            Some(said) => ContentBlock::tool_result(&call.id, said, false),
            None => make_again(deps, cfg, &history[..added], &call, safe)
                .unwrap_or_else(|| ContentBlock::tool_result(&call.id, OUTCOME_UNKNOWN, true)),
        };
        let of_it = |b: &&mut ContentBlock| matches!(b, ContentBlock::ToolResult { tool_use_id, .. } if *tool_use_id == call.id);
        if let Some(block) = history[added].content.iter_mut().find(of_it) {
            *block = result;
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A later turn in the session may use tools too, or its model the same call id again.
    #[test]
    fn what_a_cut_step_did_goes_back_beside_it_whatever_came_later() {
        let step = Message {
            id: Some("cut".into()),
            ..call("t2", "book", json!({}))
        };
        let menu = ContentBlock::tool_result("t1", "soup", false);
        let waiting: ApprovalCheckpoint = serde_json::from_value(json!({
            "id": "a", "bundle_id": "b", "session_id": "s", "nonce": "n", "digest": "d",
            "tool_call": {"id": "t2", "name": "book", "input": {}},
            "expires_at_ms": 1, "min_approver_trust": "family", "call_index": 1,
            "completed": [menu], "assistant_message_id": "cut",
        }))
        .unwrap();
        for later in ["t2", "t9"] {
            let result = ContentBlock::tool_result(later, "done", false);
            let history = vec![
                opening("book it", "k"),
                step.clone(),
                Message::user_text("And the time?"),
                call(later, "clock", json!({})),
                Message::user(vec![result]),
            ];
            let whole = with_cut_step(&history, &waiting);
            assert_eq!(whole.len(), history.len() + 1, "{later}");
            assert_eq!(whole[2].content, std::slice::from_ref(&menu), "{later}");
            assert_eq!(with_cut_step(&whole, &waiting), whole, "only once");
        }
    }

    #[test]
    fn a_kept_command_that_was_cancelled_is_told_as_cut_off() {
        let (_dir, store) = store();
        store
            .record_inbound(
                &ouro_arc::InboundEvent {
                    transport: "cli",
                    idempotency_key: "k",
                    payload: &json!({}),
                },
                1,
            )
            .unwrap();
        store.begin_turn("k", 1, 1).unwrap();
        for cancelled in [false, true] {
            let mut history = vec![opening("book it", "k"), call("t1", "shell", json!({}))];
            store.note_turn_step("k", crate::ENGINE_VERSION).unwrap();
            let out = json!({"cancelled": cancelled, "exit_code": null}).to_string();
            let out = ouro_core::outside::mark(ouro_hands::COMMAND_OUTPUT, &out);
            let result = ContentBlock::tool_result("t1", out, cancelled);
            store
                .keep_call_result("k", 1, &serde_json::to_value(result).unwrap())
                .unwrap();
            let Found::Steps { ask, .. } = found(&store, &mut history) else {
                panic!("it goes on")
            };
            assert_eq!(ask.contains(LET_GO), !cancelled);
            assert_eq!(ask.contains(GO_ON), cancelled);
        }
    }

    #[test]
    fn a_turn_hears_of_another_version_only_when_it_moved_to_one() {
        assert_eq!(moved(None, "v2-2.0.10"), None, "nobody said");
        assert_eq!(moved(Some("v2-2.0.10"), "v2-2.0.10"), None);
        let said = moved(Some("v2-2.0.9"), "v2-2.0.10").unwrap();
        assert!(said.contains("from ouro-v2 v2-2.0.9 to v2-2.0.10 while"));
        assert!(said.contains("/v2-2.0.9...v2-2.0.10 lists what changed.]"));
        let back = moved(Some("v2-2.0.10"), "v2-2.0.9").unwrap();
        assert!(back.contains("from ouro-v2 v2-2.0.10 to v2-2.0.9 while"));
        assert!(back.contains("/v2-2.0.9...v2-2.0.10 lists what you no longer have.]"));
        for own in ["0.1.0", "v2-2.0.9-dev"] {
            assert!(
                !moved(Some(own), "v2-2.0.10").unwrap().contains("http"),
                "{own}"
            );
        }
    }

    #[test]
    fn a_turn_is_told_until_what_it_was_told_is_saved() {
        let (_dir, store) = store();
        let event = ouro_arc::InboundEvent {
            transport: "cli",
            idempotency_key: "k",
            payload: &json!({}),
        };
        store.record_inbound(&event, 1).unwrap();
        let mut attempt = 0;
        let mut told = |step_on: Option<&str>| {
            attempt += 1;
            store.begin_turn("k", 9, attempt).unwrap();
            let mut history = vec![
                opening("book it", "k"),
                call("t1", "lookup", json!({})),
                Message::user(vec![ContentBlock::tool_result("t1", "ok", false)]),
            ];
            let Found::Steps { ask, .. } = found(&store, &mut history) else {
                panic!("the turn goes on from its steps")
            };
            if let Some(version) = step_on {
                store.note_turn_runs("k", version).unwrap();
            }
            store.fail_turn("k", "cut", 9).unwrap();
            ask.contains("You moved from ouro-v2 v2-0.0.1 to ")
        };
        assert!(!told(Some("v2-0.0.1")), "nobody had said what it was on");
        assert!(told(None), "this one dies before it has done anything");
        assert!(told(Some(crate::ENGINE_VERSION)));
        assert!(!told(None), "it has read it, and may have acted on it");
    }
    use ouro_arc::SideEffectAttempt;
    use ouro_core::policy::ApprovalStore;
    use serde_json::{Value, json};

    fn opening(text: &str, key: &str) -> Message {
        mark(Message::user_text(text), key)
    }

    /// What a request says in place of a refused turn with `evidence` and `steps`.
    fn told(evidence: &str, key: &str, steps: Vec<Message>) -> Vec<String> {
        let mut turn = vec![opening("SECRET", key)];
        let block = ouro_mind::prompt::render_turn_context(evidence).unwrap();
        turn[0].content.insert(0, ContentBlock::text(block));
        turn.extend(steps);
        for message in &mut turn {
            message.removed = Some(REFUSED.into());
        }
        turn.insert(0, Message::user_text("before"));
        turn.push(Message::user_text("after"));
        let len = turn.len();
        note_refused(&mut turn);
        assert_eq!(
            turn.len(),
            len,
            "a provider's error points at a place in the list"
        );
        let sent = turn.iter().filter(|m| m.removed.is_none());
        let said: Vec<String> = sent.map(Message::text).collect();
        assert_eq!((&*said[0], &*said[said.len() - 1]), ("before", "after"));
        assert!(!said.concat().contains("SECRET"), "{said:?}");
        said[1..said.len() - 1].to_vec()
    }

    #[test]
    fn a_refused_turn_leaves_one_note_that_says_how_each_call_ended() {
        let ended = [
            ("sent", "SECRET", false),
            ("failed", "SECRET", true),
            ("cut", "interrupted: SECRET", true),
            ("hooked", "blocked by hook: SECRET", true),
            ("skipped", "skipped: cancelled", true),
        ];
        let mut steps = Vec::new();
        // Every call has the same id, one by one and then together.
        for (name, result, error) in ended {
            steps.push(call("c", name, json!({"text": "SECRET"})));
            steps.push(Message::user(vec![ContentBlock::tool_result(
                "c", result, error,
            )]));
        }
        steps.push(Message::assistant(vec![
            ContentBlock::tool_use("c", "first", json!({})),
            ContentBlock::tool_use("c", "second", json!({})),
            ContentBlock::tool_use("c", "waiting", json!({})),
        ]));
        steps.push(Message::user(vec![
            ContentBlock::tool_result("c", "SECRET", false),
            ContentBlock::tool_result("c", "SECRET", true),
        ]));
        let evidence = "time_utc: 2027-03-04T05:06:07Z\nsense: chat\nmessage_id: m1\nsender: Nora (friend_id: nora)\ntrust: Friend";
        let [note] = &told(evidence, "k1", steps)[..] else {
            panic!("one note for the whole turn");
        };
        for part in [
            "on Nora's message, at 2027-03-04T05:06:07",
            "still be waiting for an answer",
            "sent (finished), failed (failed), cut (not known to have finished), \
             hooked (not known to have finished), skipped (not run), \
             first (finished), second (failed), waiting (not known to have finished)",
            "Look whether an unknown one went through",
            "`message` set to its `id`",
        ] {
            assert!(note.contains(part), "no {part:?} in {note}");
        }
    }

    #[test]
    fn a_refused_jobs_note_names_no_sender_and_no_key() {
        let evidence = "time_utc: 2027-03-04T05:06:07Z\nsense: scheduler\ntrust: Own";
        let note = told(evidence, "job-1", Vec::new()).concat();
        assert!(
            note.contains("a task of yours, with nobody writing"),
            "{note}"
        );
        for part in ["waiting for an answer", "had called", "Look whether"] {
            assert!(!note.contains(part), "{part:?} in {note}");
        }
        assert!(!note.contains("job-1"), "a guest would read it too: {note}");
    }

    #[test]
    fn a_refused_turn_that_had_gone_on_leaves_one_note_and_the_next_one_its_own() {
        let evidence = "time_utc: 2027-03-04T05:06:07Z\nsense: chat\ntrust: Friend";
        let again = |key: &str| {
            let block = ouro_mind::prompt::render_turn_context(evidence).unwrap();
            opening(&block, key)
        };
        let steps = vec![call("a", "sent", json!({})), again("k"), again("other")];
        let notes = told(evidence, "k", steps);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].contains("sent ("), "{notes:?}");
    }

    fn call(id: &str, name: &str, input: Value) -> Message {
        Message::assistant(vec![ContentBlock::tool_use(id, name, input)])
    }

    /// What `find` leaves of a turn `k` in session `desk` whose history is `history`.
    fn found(store: &ArcStore, history: &mut Vec<Message>) -> Found {
        let req = TurnRequest::new("desk", "book it");
        find(store, &req, "k", history, &|tool| tool.starts_with("look")).unwrap()
    }

    #[test]
    fn a_call_that_never_began_is_told_so_and_one_that_may_have_is_not() {
        let none = json!({});
        let told = |calls: &[&str], kept: &[usize]| {
            let calls: Vec<_> = calls.iter().map(|name| (*name, *name, &none)).collect();
            let ended = |at: &usize| ContentBlock::tool_result(calls[*at].0, "ok", false);
            let kept: Vec<_> = kept.iter().map(ended).collect();
            not_begun(&calls, &kept, |tool| tool.starts_with("look"))
        };
        assert_eq!(told(&[WAIT, "send"], &[]), [false, true]);
        assert_eq!(told(&["shell", WAIT, "send"], &[0]), [false, false, true]);
        // Reads run beside the wait.
        let reads = ["look", WAIT, "look_up", "send"];
        assert_eq!(told(&reads, &[0]), [false, false, false, true]);
        // What can't be told from a result that couldn't be kept.
        assert_eq!(told(&["shell", "send"], &[]), [false; 2]);
        assert_eq!(told(&["shell", WAIT, "send"], &[]), [false; 3]);
        assert_eq!(told(&[WAIT, "send", "act"], &[1]), [false; 3]);
    }

    #[test]
    fn a_result_that_cannot_be_read_says_that_any_call_may_have_run() {
        let (_dir, store) = store();
        let calls = [WAIT, "shell"].map(|name| ContentBlock::tool_use(name, name, json!({})));
        let mut history = vec![opening("book it", "k"), Message::assistant(calls.into())];
        let req = TurnRequest::new("desk", "book it");
        let odd = || Ok(vec![json!("odd")]);
        find_with(&store, &req, "k", &mut history, &|_| false, odd).unwrap();
        let unknown = ContentBlock::tool_result("shell", OUTCOME_UNKNOWN, true);
        assert_eq!(history[2].content[1], unknown);
    }

    #[test]
    fn an_order_that_never_began_keeps_its_number() {
        let pay = json!({"item": "tea"});
        let key = |told: String| {
            let cfg = ouro_core::turn::TurnConfig {
                cause: Some(ouro_core::turn::Cause::new("k")),
                ..ouro_core::turn::TurnConfig::new("b", "desk", "outward", "m")
            };
            let history = vec![
                opening("book it", "k"),
                call("t1", "mcp__shop__buy", pay.clone()),
                Message::user(vec![ContentBlock::tool_result("t1", told, true)]),
            ];
            restore_calls(&history, "k", &cfg);
            cfg.cause.unwrap().action_key("mcp__shop__buy", &pay)
        };
        let first = ouro_core::turn::Cause::new("k").action_key("mcp__shop__buy", &pay);
        assert_eq!(key(never_began("mcp__shop__buy")), first);
        let with_files = never_began("mcp__shop__buy") + LOOK_AT_ITS_FILES;
        assert_eq!(key(with_files), first);
        assert_ne!(key("sold out".into()), first, "that one was made");
    }

    #[test]
    fn a_call_queued_behind_a_wait_for_a_sub_agent_did_not_run() {
        let (_dir, store) = store();
        let calls = ["subagent_wait", "shell"]
            .map(|name| ContentBlock::tool_use(name, name, json!({"id": "sub-1"})));
        let mut history = vec![opening("book it", "k"), Message::assistant(calls.into())];
        let Found::Steps { ask, .. } = found(&store, &mut history) else {
            panic!("the turn goes on from its steps")
        };
        let told = history[2].content.iter().map(|b| match b {
            ContentBlock::ToolResult { content, .. } => content.as_str(),
            _ => "",
        });
        let told: Vec<_> = told.collect();
        assert!(
            told[0].contains("Call it again with the same id"),
            "{told:?}"
        );
        assert!(told[1].contains("`shell` did not run"), "{told:?}");
        assert!(ask.contains(LET_GO), "nothing was lost");
    }

    fn store() -> (tempfile::TempDir, ArcStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        (dir, store)
    }

    fn back(history: &mut Vec<Message>, waiting: &ApprovalCheckpoint, trust: Trust, now: u64) {
        let ran_out = now >= waiting.expires_at_ms;
        bring_back(history, waiting, trust, ran_out, |_| Ok(Vec::new())).unwrap();
    }

    #[test]
    fn a_call_that_had_ended_keeps_its_result_when_a_later_one_is_cut_off() {
        let (_dir, store) = store();
        let event = ouro_arc::InboundEvent {
            transport: "cli",
            idempotency_key: "k",
            payload: &json!({}),
        };
        store.record_inbound(&event, 1).unwrap();
        store.begin_turn("k", 9, 1).unwrap();
        let ended = ContentBlock::tool_result("t1", "sent it", false);
        store
            .keep_call_result("k", 1, &serde_json::to_value(&ended).unwrap())
            .unwrap();
        // Some models give two calls of a step the same id.
        let mut twice = vec![
            opening("book it", "k"),
            Message::assistant(vec![ContentBlock::tool_use("t1", "shell", json!({})); 2]),
        ];
        found(&store, &mut twice);
        let lost = ContentBlock::tool_result("t1", OUTCOME_UNKNOWN, true);
        assert_eq!(twice[2].content, [ended.clone(), lost]);
        let both = ["t1", "t2"].map(|id| ContentBlock::tool_use(id, "shell", json!({})));
        let mut history = vec![opening("book it", "k"), Message::assistant(both.into())];
        let Found::Steps { ask, .. } = found(&store, &mut history) else {
            panic!("the turn goes on from its steps")
        };
        let unknown = ContentBlock::tool_result("t2", OUTCOME_UNKNOWN, true);
        assert_eq!(history[2].content, [ended, unknown]);
        assert!(ask.contains(GO_ON));
    }

    #[test]
    fn a_new_approval_mailbox_restores_reads_on_its_own_continuations() {
        let mut first = Message::user_text(ouro_core::turn::CONTINUE_PROMPT);
        first.read_notes.push("send:one:line".into());
        let mut other = first.clone();
        other.read_notes = vec!["send:other:line".into()];
        let mut last = first.clone();
        last.read_notes = vec!["send:two:line".into()];
        let history = [
            opening("ask", "k"),
            first,
            opening("unrelated", "other"),
            other,
            opening(GO_ON, "k"),
            last,
        ];
        let cancel = ouro_core::CancelToken::new();
        restore_read_notes(&history, "k", &cancel);
        assert_eq!(
            cancel.steer_notes().read,
            ["send:one:line", "send:two:line"]
        );
    }

    #[test]
    fn an_answered_step_moves_behind_what_was_said_since_and_keeps_its_turn() {
        let waiting: ApprovalCheckpoint = serde_json::from_value(json!({
            "id": "cp", "bundle_id": "b", "session_id": "desk", "nonce": "n", "digest": "d",
            "tool_call": {"id": "pay", "name": "wire_money", "input": {}},
            "expires_at_ms": 100, "min_approver_trust": "family", "call_index": 0,
            "completed": [], "assistant_message_id": "step",
        }))
        .unwrap();
        let sent = json!({"sense": "chat", "conversation_id": "c", "text": "On it"});
        let asked = vec![
            opening("pay the invoice", "asked"),
            call("say", "send_message", sent),
            Message::user(vec![ContentBlock::tool_result("say", "sent", false)]),
            call("pay", "wire_money", json!({})).with_id("step"),
        ];

        let mut last = asked.clone();
        back(&mut last, &waiting, Trust::Friend, 1);
        assert_eq!(last, asked, "a step still at the end stays where it is");

        let mut history = asked.clone();
        history.push(opening("what's the weather", "later"));
        history.push(Message::assistant_text("Dry."));
        let mut late = history.clone();
        back(&mut late, &waiting, Trust::Friend, 100);
        assert_eq!(late, history, "an expired call is settled where it is");

        back(&mut history, &waiting, Trust::Friend, 1);
        let ids: Vec<_> = history.iter().map(|m| m.id.as_deref()).collect();
        assert_eq!(ids.last(), Some(&Some("step")));
        assert_eq!(ids.iter().filter(|id| **id == Some("step")).count(), 1);
        let note = &history[history.len() - 2];
        assert!(note.text().contains(ANSWERED_LATER), "{}", note.text());
        assert!(note.text().contains("trust: Friend"), "{}", note.text());
        assert_eq!(turn_key(note), Some("asked"));
        // What the turn did before it waited is still its own; the later turn's reply isn't.
        let own = own_steps(&history, "asked");
        assert_eq!(own.len(), 5);
        assert_eq!(own[1], asked[1]);
        assert!(own.iter().all(|m| m.text() != "Dry."));

        // A step whose own opening is gone never passes for the turn that came after it.
        let mut cut = vec![asked[3].clone(), opening("what's the weather", "later")];
        back(&mut cut, &waiting, Trust::Family, 1);
        let note = &cut[cut.len() - 2];
        assert_eq!(turn_key(note), Some("approval:cp"));
        assert_eq!(opened(&cut), cut.len() - 2);
        assert!(note.text().contains("trust: Family"), "{}", note.text());
        assert_eq!(note.group_all_family, None);

        // In a group it can't be known that everyone there may hear what Family may.
        let mut later = opening("what's the weather", "later");
        let context = "time_utc: t\nchat: group (Orchard)\ntrust: Family (saved)";
        let context = render_turn_context(context).unwrap();
        later.content.insert(0, ContentBlock::text(context));
        let mut cut = vec![asked[3].clone(), later];
        back(&mut cut, &waiting, Trust::Family, 1);
        assert_eq!(cut[cut.len() - 2].group_all_family, Some(false));
    }

    #[test]
    fn a_refusal_survives_an_old_checkpoint_without_hiding_intervening_turns() {
        let (dir, store) = store();
        store
            .record_inbound(
                &ouro_arc::InboundEvent {
                    transport: "mcp",
                    idempotency_key: "refused",
                    payload: &json!({"session":"mcp:test"}),
                },
                1,
            )
            .unwrap();
        store.begin_turn("refused", 3, 2).unwrap();
        let checkpoint = [
            opening("PRIVATE_ONE", "refused"),
            Message::assistant_text("partial"),
            opening("unrelated", "kept"),
            Message::assistant_text("finished"),
            opening("PRIVATE_TWO", "refused"),
            Message::assistant_text("independent").with_proactive_outbound(),
            Message::user_text("later note").with_id("note:other:1"),
        ];
        store
            .put_session_history_blob_cas(
                "mcp:test",
                &serde_json::to_string(&checkpoint).unwrap(),
                0,
            )
            .unwrap()
            .unwrap();
        store
            .refuse_turn(
                "refused",
                "private sentence",
                None,
                &[],
                &Default::default(),
                3,
            )
            .unwrap();
        drop(store);
        let reopened = ArcStore::open_bundle(dir.path()).unwrap();
        let mut saved: Vec<Message> =
            serde_json::from_str(&reopened.session_history_blob("mcp:test").unwrap().unwrap())
                .unwrap();
        hide_refused(&reopened, &mut saved).unwrap();
        let visible: Vec<_> = saved
            .iter()
            .filter(|m| m.removed.is_none())
            .map(Message::text)
            .collect();
        assert_eq!(
            visible,
            ["unrelated", "finished", "independent", "later note"]
        );
        assert_eq!(reopened.take_refusal_receipts("other", None, 4).unwrap(), 0);
        assert_eq!(
            reopened.take_refusal_receipts("mcp:test", None, 4).unwrap(),
            1
        );
        assert_eq!(
            reopened.take_refusal_receipts("mcp:test", None, 5).unwrap(),
            0
        );
        assert_eq!(
            reopened
                .turn_attempt("refused")
                .unwrap()
                .unwrap()
                .last_error
                .as_deref(),
            Some("refusal")
        );
    }

    #[test]
    fn a_message_that_went_out_before_the_cut_counts_as_sent_and_any_other_is_unknown() {
        let (_dir, store) = store();
        let send = json!({"sense": "imessage", "conversation_id": "sam", "text": "On my way"});
        let reply = json!({"sense": "imessage", "conversation_id": "sam", "text": "Yes",
            "in_reply_to": "m1"});
        let to = tools::sent_key("desk", "call_0", &send).unwrap();
        store
            .begin_side_effect(
                &SideEffectAttempt {
                    idempotency_key: &to,
                    action: "send",
                    digest: "d",
                    supports_idempotency: true,
                    can_reconcile: false,
                },
                1,
            )
            .unwrap();
        store
            .record_receipt(
                &to,
                &json!({"external_message_id": "m9", "delivered_at": 1}),
                2,
            )
            .unwrap();
        // The same fallback call id with other words, or in a call that isn't valid, is not it.
        for (input, sent) in [(send, true), (reply, false), (json!({}), false)] {
            let mut history = vec![
                opening("book it", "k"),
                call("call_0", "send_message", input),
            ];
            assert!(matches!(
                found(&store, &mut history),
                Found::Steps { start: 0, .. }
            ));
            let went = delivered(&history, "k");
            assert_eq!(went.len(), usize::from(sent));
            if sent {
                let first = (went[0].text.as_str(), went[0].at_ms);
                assert_eq!(first, ("On my way", Some(1)), "as first sent");
            }
            let result = serde_json::to_string(&history[2].content[0]).unwrap();
            assert_eq!(result.contains("m9"), sent, "{result}");
            assert_eq!(result.contains(OUTCOME_UNKNOWN), !sent, "{result}");
        }
        assert!(delivered(&[], "k").is_empty());
    }

    #[test]
    fn recovering_a_scheduled_send_preserves_the_a2a_submission_and_its_receipt() {
        let (_dir, store) = store();
        let session = "scheduler:synthetic";
        let req = TurnRequest::new(session, "send it");
        for (route, submission) in [("direct", "receiver_accepted"), ("relay", "relay_queued")] {
            let input = json!({"sense":" a2a ","conversation_id":"peer","text":route});
            let key = tools::sent_key(session, "call_0", &input).unwrap();
            let message_id = format!("{route}:{key}");
            store
                .begin_side_effect(
                    &SideEffectAttempt {
                        idempotency_key: &key,
                        action: "sense.outbound",
                        digest: "fixture",
                        supports_idempotency: true,
                        can_reconcile: false,
                    },
                    1,
                )
                .unwrap();
            store
                .record_receipt(
                    &key,
                    &json!({"external_message_id":message_id,"delivered_at":2}),
                    2,
                )
                .unwrap();
            let mut history = vec![
                opening("send it", "k"),
                call("call_0", "send_message", input),
            ];
            assert!(matches!(
                find(&store, &req, "k", &mut history, &|_| false).unwrap(),
                Found::Steps { .. }
            ));
            let ContentBlock::ToolResult {
                content,
                is_error: false,
                ..
            } = &history[2].content[0]
            else {
                panic!("expected recovered send receipt");
            };
            let result: Value = serde_json::from_str(content).unwrap();
            assert_eq!(result["sense"], "a2a");
            assert_eq!(result["message_id"], message_id);
            assert_eq!(result["submission"], submission);
            assert_eq!(result["submitted_at"], 2);
            assert!(result["delivered"].is_null());
            let sends = delivered(&history, "k");
            assert_eq!(sends.len(), 1);
            assert_eq!(sends[0].relay_queued(), route == "relay");
        }
    }

    #[test]
    fn a_message_another_copy_handed_to_a_turn_is_not_called_delivered() {
        let (_dir, store) = store();
        let send = json!({"sense": "teams", "conversation_id": "sam", "text": "On my way"});
        let key = tools::sent_key("desk", "call_0", &send).unwrap();
        let handed = json!({"handed": true, "sense": "teams", "conversation_id": "sam",
            "via": "mini", "external_message_id": null});
        store.record_sent_elsewhere(&key, &handed, 1).unwrap();
        let mut history = vec![
            opening("book it", "k"),
            call("call_0", "send_message", send),
        ];
        assert!(matches!(found(&store, &mut history), Found::Steps { .. }));
        let went = delivered(&history, "k");
        assert!(went[0].handed && !went[0].is_to("teams", "sam"), "{went:?}");
        let result = serde_json::to_string(&history[2].content[0]).unwrap();
        assert!(result.contains("handed"), "{result}");
    }

    #[test]
    fn only_a_purchase_that_was_cut_off_keeps_its_number_after_a_restart() {
        let (_dir, store) = store();
        let buy = "mcp__shop__place_order";
        let (lamp, desk) = (json!({"item": "lamp"}), json!({"item": "desk"}));
        let note = json!({"sense":"imessage","conversation_id":"sam","text":"Ordered"});
        let held = "skipped: this did not run yet";
        let mut history = vec![
            opening("another lamp", "earlier"),
            call("call_0", buy, lamp.clone()),
            Message::user(vec![ContentBlock::tool_result("call_0", "ordered", false)]),
            Message::assistant_text("Done."),
            opening("two lamps and a desk", "k"),
            call("call_0", buy, lamp.clone()),
            Message::user(vec![ContentBlock::tool_result("call_0", "ordered", false)]),
            call("call_0", buy, desk.clone()),
            Message::user(vec![ContentBlock::tool_result("call_0", held, true)]),
            call("call_0", "send_message", note.clone()),
            Message::user(vec![ContentBlock::tool_result("call_0", held, true)]),
            call("call_0", buy, desk.clone()),
        ];
        assert!(matches!(found(&store, &mut history), Found::Steps { .. }));
        let mut cfg = ouro_core::turn::TurnConfig::new("mock", "desk", "outward", "m");
        let cause = ouro_core::turn::Cause::new("k");
        cfg.cause = Some(std::sync::Arc::clone(&cause));
        restore_calls(&history, "k", &cfg);
        assert!(cause.action_key(buy, &lamp).ends_with("-2"));
        assert!(cause.action_key(buy, &desk).ends_with("-1"));
        assert!(cause.action_key("send_message", &note).ends_with("-1"));
    }

    #[test]
    fn an_identical_call_in_another_step_cannot_borrow_an_imessage_receipt() {
        let (_dir, store) = store();
        let send = json!({"sense":"imessage","conversation_id":"sam","text":"Here"});
        let old = tools::sent_key("desk", "call_0", &send).unwrap();
        store
            .begin_side_effect(
                &SideEffectAttempt {
                    idempotency_key: &old,
                    action: "sense.outbound",
                    digest: "d",
                    supports_idempotency: true,
                    can_reconcile: false,
                },
                1,
            )
            .unwrap();
        store
            .record_receipt(&old, &json!({"external_message_id":"earlier"}), 2)
            .unwrap();
        let mut history = vec![
            opening("book it", "k"),
            call("call_0", "send_message", send).with_id("step_new"),
        ];
        assert!(matches!(found(&store, &mut history), Found::Steps { .. }));
        assert!(delivered(&history, "k").is_empty());
        assert_eq!(
            history[2].content,
            [ContentBlock::tool_result("call_0", OUTCOME_UNKNOWN, true)]
        );
    }

    #[test]
    fn a_turn_that_had_replied_answers_with_that_reply_whatever_came_after() {
        let (_dir, store) = store();
        let mut late = Message::assistant_text("sent from another conversation");
        late.proactive_outbound = true;
        let mut history = vec![
            opening("book it", "k"),
            Message::assistant_text("Booked."),
            late,
            opening("thanks", "next"),
            Message::assistant_text("Any time."),
        ];
        assert!(matches!(
            found(&store, &mut history),
            Found::Reply(text) if text == "Booked."
        ));
    }

    #[test]
    fn a_turn_that_left_its_answer_to_another_machine_starts_over() {
        let (_dir, store) = store();
        let mut history = vec![opening("book it", "k"), Message::assistant_text("NO_REPLY")];
        assert!(goes_on(&history, "k", false));
        assert!(matches!(found(&store, &mut history), Found::Reply(_)));
        store.note_gave_way("k", true, 1).unwrap();
        assert!(!goes_on(&history, "k", true), "it is shown its message");
        assert!(matches!(found(&store, &mut history), Found::Nothing));
        // Cut off in that next try, it goes on from there.
        history.push(opening("book it", "k"));
        history.push(call("call_0", "note", json!({})));
        assert!(goes_on(&history, "k", true));
        assert!(matches!(
            found(&store, &mut history),
            Found::Steps { ask, .. } if ask.contains(NOT_LEFT_ANY_MORE)
        ));
        // Its rest is its own, not the one it was told to take.
        for (at, why) in [(2, "told to"), (3, "chose to"), (4, "chose again")] {
            store
                .record_rest("k", &json!({ "reason": why }), at)
                .unwrap();
            let rest = store.get_side_effect("rest:k").unwrap().unwrap();
            assert_eq!(rest.receipt.unwrap()["reason"], why);
        }
        // It answers after all, and then rests.
        store.note_gave_way("k", false, 5).unwrap();
        store
            .record_rest("k", &json!({ "reason": "answered" }), 6)
            .unwrap();
        assert!(
            store
                .record_rest("k", &json!({ "reason": "twice" }), 7)
                .is_err()
        );
    }

    #[test]
    fn a_turn_others_followed_is_told_which_message_it_owes() {
        let (_dir, store) = store();
        let mut history = vec![
            opening("earlier", "before"),
            opening("book it", "k"),
            call("call_0", "note", json!({})),
            opening("thanks", "next"),
            Message::assistant_text("Any time."),
        ];
        assert!(
            !goes_on(&history, "k", false),
            "it is shown its message again"
        );
        assert!(goes_on(&history[..3], "k", false), "nothing ran since");
        assert!(!goes_on(&history[..1], "k", false), "it saved nothing");
        assert!(matches!(
            found(&store, &mut history),
            Found::Steps { start: 1, ask, .. } if ask.ends_with("The message you were answering:\nbook it")
        ));
        assert_eq!(history[3].content.len(), 1, "its call is answered in place");
        assert_eq!(history.len(), 6);
    }

    #[test]
    fn a_look_that_goes_on_is_told_it_is_one_until_a_message_of_theirs_joins_it() {
        let (_dir, store) = store();
        let look = ouro_core::waiting::look_again("Nora", &["book it".into()], None);
        let req = TurnRequest::new("desk", &look);
        let ask = || {
            let mut history = vec![opening(&look, "k"), call("call_0", "note", json!({}))];
            match find(&store, &req, "k", &mut history, &|_| false).unwrap() {
                Found::Steps { ask, .. } => ask,
                _ => panic!("its steps are saved"),
            }
        };
        assert!(ask().ends_with(&look), "{}", ask());
        assert!(!ask().contains(UNTIL_REPLIED), "{}", ask());
        let joins = |key: &str, meta: Value| {
            let event = ouro_arc::InboundEvent {
                transport: "teams",
                idempotency_key: key,
                payload: &json!({"params": {"transport_meta": meta}}),
            };
            store.record_inbound(&event, 1).unwrap();
            store.join_turn("k", key, 1).unwrap();
        };
        joins("news", json!({relay::RELAY_META: {"from": "cli"}}));
        assert!(ask().ends_with(&look), "{}", ask());
        joins("theirs", json!({}));
        assert!(ask().contains(UNTIL_REPLIED), "{}", ask());
        assert!(!ask().contains(&look), "{}", ask());
    }

    #[test]
    fn a_turn_resumed_in_a_cut_reply_answers_with_all_of_it_and_a_cut_call_did_not_run() {
        let (_dir, store) = store();
        let mut history = vec![
            opening("book it", "k"),
            Message::assistant_text("Book"),
            Message::user_text(ouro_core::turn::CONTINUE_PROMPT),
            opening(GO_ON, "k"),
            Message::assistant_text("ed."),
        ];
        assert!(matches!(
            found(&store, &mut history),
            Found::Reply(text) if text == "Booked."
        ));
        let mut history = vec![
            opening("book it", "k"),
            call("call_0", "note", json!("{\"to\": \"a")),
        ];
        assert!(matches!(found(&store, &mut history), Found::Steps { .. }));
        assert_eq!(
            history[2].content,
            [ContentBlock::not_run(
                "call_0",
                cut_off_call(&json!("{\"to\": \"a")).unwrap()
            )]
        );
    }

    #[test]
    fn a_choice_of_effort_that_was_cut_off_says_it_did_not_take() {
        let (_dir, store) = store();
        let mut history = vec![
            opening("book it", "k"),
            call(
                "call_0",
                ouro_core::effort::SET_EFFORT,
                json!({"effort": "high", "for": "turn"}),
            ),
        ];
        assert!(matches!(found(&store, &mut history), Found::Steps { .. }));
        assert!(matches!(
            &history[2].content[0],
            ContentBlock::ToolResult { content, is_error: true, .. }
                if content.contains("your effort didn't change")
        ));
        assert_eq!(ouro_core::effort::chosen_effort(&history, 0, None), None);
    }

    #[test]
    fn a_call_waiting_for_approval_keeps_waiting() {
        let (_dir, store) = store();
        let checkpoint: ApprovalCheckpoint = serde_json::from_value(json!({
            "id": "cp", "bundle_id": "b", "session_id": "desk", "nonce": "n", "digest": "d",
            "tool_call": {"id": "call_0", "name": "note", "input": {}},
            "expires_at_ms": 9, "min_approver_trust": "friend", "call_index": 0, "completed": [],
        }))
        .unwrap();
        store.put(&checkpoint).unwrap();
        let mut history = vec![opening("book it", "k"), call("call_0", "note", json!({}))];
        assert!(matches!(
            found(&store, &mut history),
            Found::Approval(cp) if cp.id == "cp"
        ));
        assert_eq!(
            history.len(),
            2,
            "the call is left for the approval to answer"
        );
    }
}
