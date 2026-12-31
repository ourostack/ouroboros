//! Going on with a turn whose attempt was cut off: the daemon restarted, or the model failed.
//!
//! A turn's opening message carries its inbound key ([`mark`]), and history is saved before each
//! batch of calls runs and again with their results. So the next attempt of that key finds what
//! the turn already did: a turn that had replied answers with that reply, and any other goes on
//! after its last step. A call cut off while it ran is never run again here. It is answered from
//! its receipt when it left one, and otherwise the agent is told its outcome is unknown.

use crate::hands::{outbound_record::keep_sends_of_hidden, tools};
use crate::{Delivered, TurnRequest, deliveries};
use ouro_arc::{ArcStore, SessionHistoryTail};
use ouro_core::message::cut_off_call;
use ouro_core::policy::ApprovalCheckpoint;
use ouro_core::turn::GO_ON;
use ouro_core::{ContentBlock, Message, Role};
use ouro_sense_host::relay;

/// The result of a call that was running when its turn was cut off, with no receipt to say how
/// it ended.
const OUTCOME_UNKNOWN: &str = "interrupted: this call was running when the turn was cut off, so \
     it may or may not have finished. If it changes anything, check whether it did before you call \
     it again.";

const MARK: &str = ouro_core::effort::TURN_MARK;
const NOTE_MARK: &str = "note:";
pub(crate) const REFUSED: &str = "model refused the turn";

/// A refusal can hide a whole span, including messages with no id. Use the full projection
/// for affected histories and for notes, which have independent receipt rules.
pub(crate) fn needs_projection(
    store: &ArcStore,
    tail: &SessionHistoryTail,
) -> ouro_arc::Result<bool> {
    if tail.ids.iter().any(|id| id.starts_with(NOTE_MARK)) {
        return Ok(true);
    }
    let opened = tail.ids.iter().filter_map(|id| id.strip_prefix(MARK));
    let keys: Vec<_> = opened.chain(tail.cut_from.as_deref()).collect();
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
/// unrelated turns in the same session, so each opening starts a new span. What another session
/// sent the chat meanwhile stays, even when only a hidden turn's steps hold it.
pub(crate) fn hide_refused(store: &ArcStore, history: &mut Vec<Message>) -> ouro_arc::Result<()> {
    let keys: Vec<_> = history.iter().filter_map(turn_from_here).collect();
    let refused = store.refused_keys(&keys)?;
    let mut hidden = false;
    for message in history.iter_mut() {
        if let Some(key) = turn_from_here(message) {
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
    keep_sends_of_hidden(history);
    Ok(())
}

pub(crate) fn turn_key(message: &Message) -> Option<&str> {
    message.id.as_deref()?.strip_prefix(MARK)
}

/// The turn whose messages start here: its opening, or what a trim left of it.
pub(crate) fn turn_from_here(message: &Message) -> Option<&str> {
    turn_key(message).or(message.cut_from.as_deref())
}

/// The pending file can be gone by the next attempt. Recover only the IDs
/// checkpointed with this turn, even if another turn ran between attempts.
pub(crate) fn restore_read_notes(history: &[Message], key: &str, cancel: &ouro_core::CancelToken) {
    let mut own = false;
    for message in history {
        if let Some(turn) = turn_from_here(message) {
            own = turn == key;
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

pub(crate) fn restore_imessage_calls(
    history: &[Message],
    key: &str,
    cfg: &ouro_core::turn::TurnConfig,
) {
    let Some(cause) = &cfg.cause else { return };
    let mut own = false;
    for message in history {
        if let Some(turn) = turn_key(message) {
            own = turn == key;
        }
        if own && !message.proactive_outbound {
            for (_, name, input) in message.tool_uses() {
                if name == "send_message"
                    && input["sense"]
                        .as_str()
                        .is_some_and(|s| s.trim() == "imessage")
                {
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

/// How much of the front of `history` earlier trims left out of requests.
pub(crate) fn left_out(history: &[Message]) -> usize {
    history
        .iter()
        .rposition(|m| m.left_out)
        .map_or(0, |i| i + 1)
}

/// Moves each send that a later save put among the messages requests leave out to right after them,
/// where a trim leaves what it keeps. No trim left it out, and the person has it.
pub(crate) fn keep_sends_in_sight(history: &mut [Message]) {
    let marked = left_out(history);
    // Sorting is stable, so each side keeps its order.
    history[..marked].sort_by_key(|m| m.proactive_outbound && !m.left_out);
}

/// How much of `history` before `own` a trim may take out of the saved chat: what came before the
/// first turn that may still go on. It needs its message, who wrote it and every step it took, or
/// it would do them again.
pub(crate) fn before_waiting(
    store: &ArcStore,
    history: &[Message],
    own: usize,
    now_ms: u64,
) -> ouro_arc::Result<usize> {
    let older = &history[..own];
    let steps = older.iter().filter(|m| m.role == Role::Assistant);
    let names = older.iter().filter_map(turn_key);
    let names: Vec<_> = names.chain(steps.filter_map(|m| m.id.as_deref())).collect();
    let mut waiting = store.waiting(&names, now_ms)?;
    for (i, m) in older.iter().enumerate() {
        if m.id.as_ref().is_some_and(|id| waiting.contains(id))
            && let Some(key) = older.get(opened(&older[..=i])).and_then(turn_key)
        {
            waiting.insert(key.to_owned());
        }
    }
    let waits = |m: &Message| turn_key(m).is_some_and(|key| waiting.contains(key));
    Ok(older.iter().position(waits).unwrap_or(own))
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
pub(crate) fn delivered(mut history: &[Message], key: &str) -> Vec<Delivered> {
    let mut sent = Vec::new();
    while let Some(start) = history.iter().position(|m| turn_key(m) == Some(key)) {
        let this = &history[start..];
        let end = this
            .iter()
            .skip(1)
            .position(|m| turn_key(m).is_some())
            .map_or(this.len(), |i| i + 1);
        sent.extend(deliveries(&this[..end]));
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
    // A clean turn answers for a turn that failed on its own steps, so it leaves them out.
    let found = span(history, key).filter(|_| !req.clean_context);
    let Some((start, latest, mut end)) = found else {
        return Ok(Found::Nothing);
    };
    let mut added = None;
    let last = history[..end].iter().rposition(|m| !m.proactive_outbound);
    if let Some(at) = last.filter(|at| *at > latest && history[*at].has_tool_use()) {
        let calls = history[at].tool_uses();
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
        let mut answer = Message::user(results);
        // A trim may have left the call out since. Requests start after the last such message, so
        // an unmarked answer would go out without its call.
        answer.left_out = history[at].left_out;
        history.insert(at + 1, answer);
        added = Some(at + 1);
        end += 1;
    }
    if let Some(reply) = ouro_core::turn::finished_reply(&history[start + 1..end]) {
        return Ok(Found::Reply(reply));
    }
    let mut ask = String::from(GO_ON);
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
    fn a_trim_keeps_a_turn_that_may_still_go_on() {
        let (_dir, store) = store();
        let sense = json!({"sense_id": "imessage"});
        let turns = [("done", &sense), ("client", &json!({})), ("waits", &sense)];
        const DAY: u64 = 24 * 60 * 60 * 1000;
        let mut history = Vec::new();
        for (key, payload) in turns {
            let event = ouro_arc::InboundEvent {
                transport: "imessage",
                idempotency_key: key,
                payload,
            };
            store.record_inbound(&event, 1).unwrap();
            store.begin_turn(key, 3, 1).unwrap();
            store.fail_turn(key, "offline", 3).unwrap();
            history.push(opening("book it", key));
            history.push(Message::assistant_text("On it."));
        }
        store.complete_turn("done").unwrap();
        history.push(Message::user_text("mine"));
        let before = |own, now| before_waiting(&store, &history, own, now).unwrap();
        assert_eq!(before(6, DAY), 2);
        // The turn that runs now isn't one it waits for.
        assert_eq!(before(2, DAY), 2);
        // Nothing may ever try them again.
        assert_eq!(before(6, DAY + 2), 6);
        store.complete_turn("client").unwrap();
        assert_eq!(before(6, DAY), 4);
        store.complete_turn("waits").unwrap();
        assert_eq!(before(6, DAY), 6);
    }

    /// The turn that was told of it was refused after a trim had marked that turn.
    #[test]
    fn a_send_saved_among_what_requests_leave_out_is_seen_again() {
        let left = |text: &str| Message {
            left_out: true,
            ..Message::user_text(text)
        };
        let sent = Message::assistant_text("sent").with_proactive_outbound();
        let mut history = vec![left("one"), sent, left("two"), Message::user_text("now")];
        keep_sends_in_sight(&mut history);
        let texts: Vec<_> = history.iter().map(Message::text).collect();
        assert_eq!(texts, ["one", "two", "sent", "now"]);
        assert_eq!(left_out(&history), 2);
    }

    #[test]
    fn an_answer_to_a_cut_off_call_stays_with_the_call_a_trim_left_out() {
        let (_dir, store) = store();
        for trimmed in [true, false] {
            let mut history = vec![
                opening("book it", "k"),
                call("call_0", "bash", json!({"command": "book"})),
                opening("anything new?", "later"),
            ];
            for message in &mut history[..2] {
                message.left_out = trimmed;
            }
            let Found::Steps { added, .. } = found(&store, &mut history) else {
                panic!("the turn goes on from its steps");
            };
            assert_eq!(added, Some(2));
            assert_eq!(left_out(&history), if trimmed { 3 } else { 0 });
        }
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
