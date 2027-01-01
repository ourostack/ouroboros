//! Going on with a turn whose attempt was cut off: the daemon restarted, or the model failed.
//!
//! A turn's opening message carries its inbound key ([`mark`]), and history is saved before each
//! batch of calls runs and again with their results. So the next attempt of that key finds what
//! the turn already did: a turn that had replied answers with that reply, and any other goes on
//! after its last step. A call cut off while it ran is never run again here. It is answered from
//! its receipt when it left one, and otherwise the agent is told its outcome is unknown.

use crate::{Delivered, TurnRequest, deliveries, hands::tools};
use ouro_arc::ArcStore;
use ouro_core::message::cut_off_call;
use ouro_core::policy::{ApprovalCheckpoint, ApprovalStage};
use ouro_core::turn::{GO_ON, LET_GO};
use ouro_core::{ContentBlock, Message, Role, Trust};
use ouro_mind::prompt::{attach_turn_context, render_turn_context, turn_context_of};
use ouro_sense_host::relay;

/// The result of a call that was running when its turn was cut off, with no receipt to say how
/// it ended.
const OUTCOME_UNKNOWN: &str = "interrupted: this call was running when the turn was cut off, so \
     it may or may not have finished. If it changes anything, check whether it did before you call \
     it again.";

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
    turn_key(message).is_some()
        || message
            .id
            .as_deref()
            .is_some_and(|id| id.starts_with(NOTE_MARK))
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
    for message in history.iter().filter(|m| turn_key(m) == Some(key)) {
        for id in &message.read_notes {
            cancel.read_note(id);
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

/// Counts the calls turn `key` already made whose number matters: its iMessages, and its calls of
/// MCP tools, so buying the same thing again on purpose is another order after a restart too. An
/// MCP call that was cut off keeps its number for the next try.
pub(crate) fn restore_calls(history: &[Message], key: &str, cfg: &ouro_core::turn::TurnConfig) {
    let Some(cause) = &cfg.cause else { return };
    let mut own = false;
    for (at, message) in history.iter().enumerate() {
        if let Some(turn) = turn_key(message) {
            own = turn == key;
        }
        if own && !message.proactive_outbound {
            let ended = |id: &str| {
                let results = history.get(at + 1).into_iter().flat_map(|m| &m.content);
                results.into_iter().any(|b| {
                    matches!(b, ContentBlock::ToolResult { tool_use_id, content, .. }
                        if tool_use_id == id && content != OUTCOME_UNKNOWN)
                })
            };
            for (id, name, input) in message.tool_uses() {
                let imessage = name == "send_message"
                    && input["sense"]
                        .as_str()
                        .is_some_and(|s| s.trim() == "imessage");
                if imessage || (name.starts_with("mcp__") && ended(id)) {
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

/// Only the interrupted step's own send can keep this turn waiting. A previous
/// turn with the same call id or a different session must not delay it.
pub(crate) fn interrupted_sends(
    store: &ArcStore,
    req: &TurnRequest,
    history: &[Message],
) -> ouro_arc::Result<Vec<String>> {
    let Some(key) = req.inbound_key.as_deref().filter(|_| !req.clean_context) else {
        return Ok(Vec::new());
    };
    let Some((_, latest, end)) = span(history, key) else {
        return Ok(Vec::new());
    };
    let Some(last) = history[latest + 1..end]
        .iter()
        .rev()
        .find(|m| !m.proactive_outbound)
    else {
        return Ok(Vec::new());
    };
    let Some(step) = last.id.as_deref() else {
        return Ok(Vec::new());
    };
    let mut pending = Vec::new();
    for (id, name, input) in last.tool_uses() {
        if name == "send_message"
            && let Some(send) =
                store.bound_send(&tools::send_binding(&req.session, key, step, id, input))?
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

/// `history` with what the step `waiting` stopped had finished by then, which only the checkpoint
/// holds until the turn goes on.
pub(crate) fn with_cut_step(history: &[Message], waiting: &ApprovalCheckpoint) -> Vec<Message> {
    let mut history = history.to_vec();
    let calls = |m: &Message| m.tool_uses().iter().any(|c| c.0 == waiting.tool_call.id);
    let result = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { .. });
    if let Some(at) = history.iter().rposition(calls)
        && !(history[at + 1..].iter()).any(|m| m.content.iter().any(result))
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
/// `trust` is for a turn whose opening is no longer on record.
pub(crate) fn bring_back(
    history: &mut Vec<Message>,
    waiting: &ApprovalCheckpoint,
    trust: Trust,
    now_ms: u64,
) {
    let expires = matches!(
        waiting.stage,
        ApprovalStage::Pending | ApprovalStage::Expiring { .. }
    );
    if expires && now_ms >= waiting.expires_at_ms {
        // An expired call is settled where it is.
        return;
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
            if history.get(at + 1).is_none_or(answered) {
                return;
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
        None => return,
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

/// What turn `key` was handed that the host still leaves to it, as it read it.
fn left_with(store: &ArcStore, key: &str) -> ouro_arc::Result<Vec<String>> {
    let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
    let mut left = Vec::new();
    for joined in store.joined_to(key)? {
        if let Some(payload) = store.find_payload(sql, &[&joined])? {
            let text = &payload["params"]["content_blocks"][0]["text"];
            left.extend(
                text.as_str()
                    .filter(|t| relay::holds_handed(t))
                    .map(str::to_string),
            );
        }
    }
    Ok(left)
}

/// Whether other turns ran in this conversation since one left off, given what follows its steps.
/// It is then told again which message it is about.
fn others_ran(since: &[Message]) -> bool {
    since.iter().any(|m| m.role == Role::User)
}

/// Whether turn `key` goes on from saved steps without being shown its message again ([`find`]).
pub(crate) fn goes_on(history: &[Message], key: &str) -> bool {
    span(history, key).is_some_and(|(start, _, end)| {
        !others_ran(&history[end..])
            || ouro_core::turn::finished_reply(&history[start + 1..end]).is_some()
    })
}

/// Finds what an earlier attempt of turn `key` left in `history`, answering in place the calls
/// it was cut off in.
pub(crate) fn find(
    store: &ArcStore,
    req: &TurnRequest,
    key: &str,
    history: &mut Vec<Message>,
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
    let last = history[..end].iter().rposition(|m| !m.proactive_outbound);
    if let Some(at) = last.filter(|at| *at > latest && history[*at].has_tool_use()) {
        let calls = history[at].tool_uses_in_execution_order();
        let waiting = store.list_approvals(None)?.into_iter().find(|cp| {
            cp.session_id == req.session && calls.iter().any(|(id, ..)| *id == cp.tool_call.id)
        });
        if let Some(checkpoint) = waiting {
            return Ok(Found::Approval(Box::new(checkpoint)));
        }
        let mut results = Vec::new();
        for (id, name, input) in calls {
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
                    let why = "interrupted: your effort didn't change. Call it again if you still want it to.";
                    ContentBlock::tool_result(id, why, true)
                }
                None => {
                    let why = cut_off_call(input).unwrap_or_else(|| OUTCOME_UNKNOWN.into());
                    ContentBlock::tool_result(id, why, true)
                }
            });
        }
        history.insert(at + 1, Message::user(results));
        added = Some(at + 1);
        end += 1;
    }
    if let Some(reply) = ouro_core::turn::finished_reply(&history[start + 1..end]) {
        return Ok(Found::Reply(reply));
    }
    // A call answered just above was cut off, whatever the last attempt noted.
    let whole = let_go && added.is_none();
    let mut ask = String::from(if whole { LET_GO } else { GO_ON });
    // The host left the turn what it was handed before it last wrote, and settles the rest itself.
    // Ask what it did: a turn can write in ways its history doesn't show going out.
    let texts = history[start..end]
        .iter()
        .rev()
        .flat_map(|m| m.content.iter().rev());
    let mut handed = texts.filter_map(|b| match b {
        ContentBlock::Text { text, .. } if relay::holds_handed(text) => Some(text),
        _ => None,
    });
    if let Some(last) = handed.next()
        && !left_with(store, key)?
            .iter()
            .any(|kept| last.contains(kept))
    {
        ask = format!("{ask}\n\n{}", relay::SEEN_TO);
    }
    let changed = changed_files(&history[start + 1..end]);
    if !changed.is_empty() {
        ask = format!("{ask}\n\n{CHANGED}\n{}", changed.join("\n"));
    }
    if others_ran(&history[end..]) {
        ask = format!("{ask}\n\nThe message you were answering:\n{}", req.message);
    }
    Ok(Found::Steps { start, ask, added })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ouro_arc::SideEffectAttempt;
    use ouro_core::policy::ApprovalStore;
    use serde_json::{Value, json};

    fn opening(text: &str, key: &str) -> Message {
        mark(Message::user_text(text), key)
    }

    fn call(id: &str, name: &str, input: Value) -> Message {
        Message::assistant(vec![ContentBlock::tool_use(id, name, input)])
    }

    /// What `find` leaves of a turn `k` in session `desk` whose history is `history`.
    fn found(store: &ArcStore, history: &mut Vec<Message>) -> Found {
        find(store, &TurnRequest::new("desk", "book it"), "k", history).unwrap()
    }

    fn store() -> (tempfile::TempDir, ArcStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        (dir, store)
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
        bring_back(&mut last, &waiting, Trust::Friend, 1);
        assert_eq!(last, asked, "a step still at the end stays where it is");

        let mut history = asked.clone();
        history.push(opening("what's the weather", "later"));
        history.push(Message::assistant_text("Dry."));
        let mut late = history.clone();
        bring_back(&mut late, &waiting, Trust::Friend, 100);
        assert_eq!(late, history, "an expired call is settled where it is");

        bring_back(&mut history, &waiting, Trust::Friend, 1);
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
        bring_back(&mut cut, &waiting, Trust::Family, 1);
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
        bring_back(&mut cut, &waiting, Trust::Family, 1);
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

    /// What it wrote before a tool call goes out on some chats and not on others, and its history
    /// looks the same: only the host knows whether the line still waits for it.
    #[test]
    fn a_retry_leaves_out_a_handed_line_only_when_the_host_did_not_leave_it_to_the_turn() {
        let (_dir, store) = store();
        let handed = |key: &str, text| {
            let line = relay::Handed {
                from: "cli",
                text,
                in_reply_to: None,
                key,
            };
            let framed = line.framed();
            let payload = json!({"params": {"content_blocks": [{"type": "text", "text": framed}]}});
            let event = ouro_arc::InboundEvent {
                transport: "teams",
                idempotency_key: key,
                payload: &payload,
            };
            store.record_inbound(&event, 1).unwrap();
            framed
        };
        let (train, gate) = (
            handed("train", "Your train is at 9"),
            handed("gate", "It's gate 4"),
        );
        let history = |last: &[&str]| {
            let mut history = vec![
                opening("book it", "k"),
                Message::user_text(&train),
                Message::assistant(vec![
                    ContentBlock::text("Let me check."),
                    ContentBlock::tool_use("t1", "lookup", json!({})),
                ]),
                Message::user(vec![ContentBlock::tool_result("t1", "ok", false)]),
            ];
            history.extend(last.iter().map(|text| Message::user_text(*text)));
            history
        };
        let told = |last: &[&str]| match found(&store, &mut history(last)) {
            Found::Steps { ask, .. } => ask.contains(relay::SEEN_TO),
            _ => panic!("the turn goes on from its steps"),
        };
        assert!(told(&[]), "it has gone out as written");
        store.join_turn("k", "train", 2).unwrap();
        assert!(!told(&[]), "the host waits for this turn to say it");
        assert!(told(&[&gate]), "one read since it last wrote");
        store.join_turn("k", "gate", 3).unwrap();
        assert!(!told(&[&gate]));
        store.leave_turn("k", "train").unwrap();
        store.leave_turn("k", "gate").unwrap();
        assert!(told(&[&gate]));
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
        assert!(delivered(&history, "k").is_empty(), "{:?}", history[2]);
        let result = serde_json::to_string(&history[2].content[0]).unwrap();
        assert!(result.contains("handed"), "{result}");
    }

    #[test]
    fn only_a_purchase_that_was_cut_off_keeps_its_number_after_a_restart() {
        let (_dir, store) = store();
        let buy = "mcp__shop__place_order";
        let (lamp, desk) = (json!({"item": "lamp"}), json!({"item": "desk"}));
        let mut history = vec![
            opening("another lamp", "earlier"),
            call("call_0", buy, lamp.clone()),
            Message::user(vec![ContentBlock::tool_result("call_0", "ordered", false)]),
            Message::assistant_text("Done."),
            opening("two lamps and a desk", "k"),
            call("call_0", buy, lamp.clone()),
            Message::user(vec![ContentBlock::tool_result("call_0", "ordered", false)]),
            call("call_0", buy, desk.clone()),
        ];
        assert!(matches!(found(&store, &mut history), Found::Steps { .. }));
        let mut cfg = ouro_core::turn::TurnConfig::new("mock", "desk", "outward", "m");
        let cause = ouro_core::turn::Cause::new("k");
        cfg.cause = Some(std::sync::Arc::clone(&cause));
        restore_calls(&history, "k", &cfg);
        assert!(cause.action_key(buy, &lamp).ends_with("-2"));
        assert!(cause.action_key(buy, &desk).ends_with("-1"));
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
    fn a_turn_others_followed_is_told_which_message_it_owes() {
        let (_dir, store) = store();
        let mut history = vec![
            opening("earlier", "before"),
            opening("book it", "k"),
            call("call_0", "note", json!({})),
            opening("thanks", "next"),
            Message::assistant_text("Any time."),
        ];
        assert!(!goes_on(&history, "k"), "it is shown its message again");
        assert!(goes_on(&history[..3], "k"), "nothing ran since");
        assert!(!goes_on(&history[..1], "k"), "it saved nothing");
        assert!(matches!(
            found(&store, &mut history),
            Found::Steps { start: 1, ask, .. } if ask.ends_with("The message you were answering:\nbook it")
        ));
        assert_eq!(history[3].content.len(), 1, "its call is answered in place");
        assert_eq!(history.len(), 6);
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
            [ContentBlock::tool_result(
                "call_0",
                cut_off_call(&json!("{\"to\": \"a")).unwrap(),
                true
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
