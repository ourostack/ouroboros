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
use ouro_core::policy::ApprovalCheckpoint;
use ouro_core::turn::GO_ON;
use ouro_core::{ContentBlock, Message, Role};
use ouro_sense_host::relay;

/// The result of a call that was running when its turn was cut off, with no receipt to say how
/// it ended.
const OUTCOME_UNKNOWN: &str = "interrupted: this call was running when the turn was cut off, so \
     it may or may not have finished. If it changes anything, check whether it did before you call \
     it again.";

const MARK: &str = "turn:";
pub(crate) const STALLED_BATCH: &str = "interrupted:tool-results";
const NOTE_MARK: &str = "note:";
pub(crate) const REFUSED: &str = "model refused the turn";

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
    for message in history {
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
    Ok(())
}

pub(crate) fn turn_key(message: &Message) -> Option<&str> {
    message.id.as_deref()?.strip_prefix(MARK)
}

/// Only pair calls with results in the same turn and step. Providers reuse call ids.
pub(crate) fn changed_files(history: &[Message], key: &str) -> Vec<String> {
    let mut own = false;
    let mut calls = Vec::new();
    let mut files = std::collections::BTreeSet::new();
    for message in history {
        if let Some(k) = turn_key(message) {
            own = k == key;
            calls.clear();
        }
        if !own || message.proactive_outbound || message.removed.is_some() {
            continue;
        }
        if message.role == Role::Assistant {
            calls = message.calls_in_order();
            continue;
        }
        for block in &message.content {
            let ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } = block
            else {
                continue;
            };
            let Some(at) = calls
                .iter()
                .position(|(id, ..)| *id == tool_use_id.as_str())
            else {
                continue;
            };
            let (_, name, input) = calls.remove(at);
            if *is_error {
                continue;
            }
            match name {
                "edit_file" | "write_file" | "append_file" => {
                    if let Some(path) = input["path"].as_str() {
                        files.insert(path.to_string());
                    }
                }
                "apply_patch" => {
                    // The patch tool's receipt lists the files it actually touched.
                    for line in content.lines().skip(1) {
                        if let Some(path) = ["  A ", "  M ", "  D ", "  R "]
                            .iter()
                            .find_map(|p| line.strip_prefix(*p))
                        {
                            files.insert(path.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    files.into_iter().collect()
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

/// A crash leaves the calls alone. A stall can also leave results from the same batch.
fn interrupted_step(
    history: &[Message],
    latest: usize,
    end: usize,
) -> Option<(usize, Option<usize>)> {
    let mut steps = history
        .iter()
        .enumerate()
        .take(end)
        .skip(latest + 1)
        .rev()
        .filter(|(_, m)| !m.proactive_outbound);
    let (last, message) = steps.next()?;
    if message.has_tool_use() {
        return Some((last, None));
    }
    if message.role != Role::User || message.id.as_deref() != Some(STALLED_BATCH) {
        return None;
    }
    let (at, calls) = steps.next()?;
    calls.has_tool_use().then_some((at, Some(last)))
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
    let Some((at, _)) = interrupted_step(history, latest, end) else {
        return Ok(Vec::new());
    };
    let last = &history[at];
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
    /// Steps from `start` on. `ask` is the message that has the agent go on from them.
    Steps { start: usize, ask: String },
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
    if let Some((at, partial)) = interrupted_step(history, latest, end) {
        let calls = history[at].calls_in_order();
        let waiting = store.list_approvals(None)?.into_iter().find(|cp| {
            cp.session_id == req.session && calls.iter().any(|(id, ..)| *id == cp.tool_call.id)
        });
        if let Some(checkpoint) = waiting {
            return Ok(Found::Approval(Box::new(checkpoint)));
        }
        let mut results = partial
            .map(|i| history[i].content.clone())
            .unwrap_or_default();
        for (index, (id, name, input)) in calls.into_iter().enumerate() {
            // Never replace another call's result, even in an incomplete older checkpoint.
            if results.get(index).is_some_and(|block| {
                !matches!(block,
                ContentBlock::ToolResult { tool_use_id, is_error: true, .. } if tool_use_id == id)
            }) {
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
            if let Some(saved) = results.get_mut(index) {
                if let Some(receipt) = receipt {
                    *saved = ContentBlock::tool_result(id, receipt, false);
                }
                continue;
            }
            results.push(match receipt {
                Some(receipt) => ContentBlock::tool_result(id, receipt, false),
                None => {
                    let why = cut_off_call(input).unwrap_or_else(|| OUTCOME_UNKNOWN.into());
                    ContentBlock::tool_result(id, why, true)
                }
            });
        }
        if let Some(i) = partial {
            history[i].content = results;
            history[i].id = None;
        } else {
            history.insert(at + 1, Message::user(results));
            end += 1;
        }
    }
    if let Some(reply) = ouro_core::turn::finished_reply(&history[start + 1..end]) {
        return Ok(Found::Reply(reply));
    }
    let mut ask = String::from(GO_ON);
    let holds = |b: &ContentBlock| matches!(b, ContentBlock::Text { text, .. } if relay::holds_handed(text));
    let steps = &history[start..end];
    let read = steps.iter().rposition(|m| m.content.iter().any(holds));
    let here = |d: &Delivered| {
        (req.reply_to.as_ref()).is_some_and(|to| d.is_to(&to.sense, &to.conversation_id))
    };
    if read.is_some_and(|at| !deliveries(&steps[at..]).iter().any(here)) {
        ask = format!("{ask}\n\n{}", relay::SEEN_TO);
    }
    // Other turns ran in this conversation since: say which message this is about.
    if history[end..].iter().any(|m| m.role == Role::User) {
        ask = format!("{ask}\n\nThe message you were answering:\n{}", req.message);
    }
    Ok(Found::Steps { start, ask })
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
    fn only_confirmed_file_changes_from_the_resuming_turn_are_reported() {
        let result =
            |text, failed| Message::user(vec![ContentBlock::tool_result("a", text, failed)]);
        let history = [
            opening("edit", "k"),
            Message::assistant(vec![
                ContentBlock::tool_use("a", "edit_file", json!({"path":"failed"})),
                ContentBlock::tool_use("a", "edit_file", json!({"path":"second"})),
            ]),
            Message::user(vec![
                ContentBlock::tool_result("a", "not found", true),
                ContentBlock::tool_result("a", "edited", false),
            ]),
            call("a", "append_file", json!({"path":"notes"})),
            result("appended", false),
            opening("another", "other"),
            call("a", "write_file", json!({"path":"unrelated"})),
            result("written", false),
            opening("continue", "k"),
            call("a", "apply_patch", json!({})),
            result(
                "applied 2 hunk(s) across 2 file(s)\n  M notes\n  A added",
                false,
            ),
            call("a", "edit_file", json!({"path":"unknown"})),
        ];
        assert_eq!(changed_files(&history, "k"), ["added", "notes", "second"]);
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
        // Execution moved rest behind the send and the interrupted call. The send's
        // receipt must not replace the result of either other call.
        let results = vec![
            ContentBlock::tool_result("call_0", "sent", false),
            ContentBlock::tool_result("work", "outcome unknown", true),
            ContentBlock::tool_result("end", "skipped", true),
        ];
        let mut batch = vec![
            opening("book it", "k"),
            Message::assistant(vec![
                ContentBlock::tool_use("end", "rest", json!({})),
                ContentBlock::tool_use("call_0", "send_message", send.clone()),
                ContentBlock::tool_use("work", "work", json!({})),
            ]),
            Message::user(results.clone()).with_id(STALLED_BATCH),
        ];
        assert!(matches!(found(&store, &mut batch), Found::Steps { .. }));
        assert_eq!(batch[2].content, results);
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
    fn an_edit_and_a_skipped_rest_with_the_same_id_still_need_a_reply() {
        let (_dir, store) = store();
        let mut history = vec![
            opening("edit it", "k"),
            Message::assistant(vec![
                ContentBlock::tool_use("a", "rest", json!({})),
                ContentBlock::tool_use("a", "edit_file", json!({"path":"changed"})),
                ContentBlock::tool_use("b", "work", json!({})),
            ]),
            Message::user(vec![
                ContentBlock::tool_result("a", "saved", false),
                ContentBlock::tool_result("b", "interrupted", true),
                ContentBlock::tool_result("a", "skipped", true),
            ])
            .with_id(STALLED_BATCH),
        ];
        assert!(matches!(found(&store, &mut history), Found::Steps { .. }));
        assert_eq!(changed_files(&history, "k"), ["changed"]);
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
        assert!(matches!(
            found(&store, &mut history),
            Found::Steps { start: 1, ask } if ask.ends_with("The message you were answering:\nbook it")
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
