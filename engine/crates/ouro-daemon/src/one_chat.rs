//! An iMessage chat with one person can have two sessions: an older version kept one for each of
//! the chat's two names. The chat goes on in one of them, and what the other holds is joined to it
//! once, each turn where its time puts it.

use crate::recent_exchange::evidence_of;
use ouro_arc::ArcStore;
use ouro_core::Message;
use ouro_core::chat_names::other_name;
use ouro_mind::prompt::turn_context_of;

/// The session of the same chat under its other name, if it can have one.
pub(crate) fn same_chat(session: &str) -> Option<String> {
    let (transport, chat) = session.split_once(':')?;
    Some(format!("{transport}:{}", other_name(chat)?))
}

/// [`same_chat`], while its history isn't joined to `session`'s yet.
pub(crate) fn other_session(arc: &ArcStore, session: &str) -> Result<Option<String>, String> {
    match same_chat(session) {
        Some(other) if !arc.flag(&joined_flag(session)).map_err(|e| e.to_string())? => {
            Ok(Some(other))
        }
        _ => Ok(None),
    }
}

/// Set once the saved history of `session` holds its other name's too: what compaction drops from
/// it later must not come back.
pub(crate) fn joined_flag(session: &str) -> String {
    format!("one-chat:{session}")
}

/// What `find` finds for `session`, or else for the same chat's other one: what a turn did there is
/// kept under that.
pub(crate) fn in_either<T>(
    session: &str,
    find: impl Fn(&str) -> ouro_arc::Result<Option<T>>,
) -> ouro_arc::Result<Option<T>> {
    match (find(session)?, same_chat(session)) {
        (None, Some(other)) => find(&other),
        (found, _) => Ok(found),
    }
}

/// `old` and `current` in the order of their turns' times. A turn both hold, as after a stop
/// before the flag was set, is kept once.
pub(crate) fn joined(old: Vec<Message>, current: Vec<Message>) -> Vec<Message> {
    let current = turns(current);
    let mut old = turns(old);
    old.retain(|(_, turn)| !current.iter().any(|(_, held)| held[0] == turn[0]));
    let mut old = old.into_iter().peekable();
    let mut all = Vec::new();
    for (at, turn) in current {
        while let Some((_, earlier)) = old.next_if(|(old_at, _)| *old_at <= at) {
            all.extend(earlier);
        }
        all.extend(turn);
    }
    all.extend(old.flat_map(|(_, turn)| turn));
    all
}

/// `history` cut where a turn with a time starts, each with that time. What comes before the first
/// one has none.
fn turns(history: Vec<Message>) -> Vec<(u64, Vec<Message>)> {
    let mut turns: Vec<(u64, Vec<Message>)> = Vec::new();
    for message in history {
        let at = turn_context_of(&message).and_then(|block| evidence_of(block).0);
        match (at, turns.last_mut()) {
            (None, Some((_, turn))) => turn.push(message),
            (at, _) => turns.push((at.unwrap_or_default(), vec![message])),
        }
    }
    turns
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::ContentBlock;
    use ouro_mind::prompt::attach_turn_context;

    fn words(text: &str) -> Vec<ContentBlock> {
        vec![ContentBlock::text(text)]
    }

    fn asked(at: &str, text: &str) -> Message {
        let evidence = format!("time_utc: 2026-03-02T{at}:00Z\nsense: imessage\nsender: Alice");
        attach_turn_context(&Message::user(words(text)), &evidence)
    }

    fn said(history: &[Message]) -> Vec<String> {
        let last = |m: &Message| match m.content.last() {
            Some(ContentBlock::Text { text, .. }) => text.clone(),
            other => format!("{other:?}"),
        };
        history.iter().map(last).collect()
    }

    #[test]
    fn both_halves_of_a_chat_are_read_in_the_order_they_were_said() {
        let old = vec![
            asked("09:00", "Is the boat ready?"),
            Message::assistant(words("Yes.")),
            asked("11:00", "And the oars?"),
            Message::assistant(words("Both.")),
        ];
        let current = vec![
            asked("10:00", "Bring rope"),
            Message::assistant(words("Yes.")),
            asked("12:00", "Thanks"),
        ];
        let all = joined(old.clone(), current.clone());
        let order = [
            "Is the boat ready?",
            "Yes.",
            "Bring rope",
            "Yes.",
            "And the oars?",
            "Both.",
            "Thanks",
        ];
        assert_eq!(said(&all), order);
        assert_eq!(
            joined(old.clone(), all.clone()),
            all,
            "joined twice, kept once"
        );

        // Through the saved sessions: once, whoever reads first, and not again after compaction.
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let (session, other) = ("imessage:any;-;+15550100", "imessage:iMessage;-;+15550100");
        for (session, history) in [(session, &current), (other, &old)] {
            let text = serde_json::to_string(history).unwrap();
            arc.put_session_history_blob_cas(session, &text, 0).unwrap();
        }
        let load = || crate::load_session_history_authoritative(&arc, session, dir.path()).unwrap();
        let first = load();
        assert_eq!(said(&first.messages), order);
        assert_eq!(load().generation, first.generation, "it is saved once");
        let cut = serde_json::to_string(&current).unwrap();
        arc.put_session_history_blob_cas(session, &cut, first.generation)
            .unwrap();
        assert_eq!(load().messages, current);
        let group = "imessage:any;+;chat100";
        assert_eq!(other_session(&arc, group), Ok(None));
    }

    /// A turn cut off in its step under the one name goes on under the other, and is told how its
    /// calls ended.
    #[test]
    fn a_call_cut_off_in_the_other_session_is_answered() {
        use ouro_arc::SideEffectAttempt;
        use ouro_core::policy::{ApprovalCheckpoint, ApprovalStore};
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let (session, other) = ("imessage:any;-;+15550100", "imessage:iMessage;-;+15550100");
        let send = serde_json::json!({"sense": "teams", "conversation_id": "sam", "text": "Hi"});
        let calls = vec![
            ContentBlock::tool_use("c1", "send_message", send.clone()),
            ContentBlock::tool_use("c2", "shell", serde_json::json!({"command": "make"})),
        ];
        let old = vec![
            crate::resume::mark(asked("09:00", "Tell Sam, then build"), "m1"),
            Message::assistant(calls),
        ];
        let current = vec![
            crate::resume::mark(asked("09:10", "Hello?"), "m2"),
            Message::assistant(words("Yes.")),
        ];
        for (session, history) in [(session, &current), (other, &old)] {
            let text = serde_json::to_string(history).unwrap();
            arc.put_session_history_blob_cas(session, &text, 0).unwrap();
        }
        let key = crate::hands::tools::sent_key(other, "c1", &send).unwrap();
        let attempt = SideEffectAttempt {
            idempotency_key: &key,
            action: "send",
            digest: "d",
            supports_idempotency: true,
            can_reconcile: false,
        };
        arc.begin_side_effect(&attempt, 1).unwrap();
        let receipt = serde_json::json!({"external_message_id": "m9", "delivered_at": 1});
        arc.record_receipt(&key, &receipt, 2).unwrap();

        // While the other one waits for an approval, each stays as it is.
        let call = ouro_core::exec::ToolCall {
            id: "c2".into(),
            name: "shell".into(),
            input: serde_json::json!({"command": "make"}),
        };
        let rng = ouro_core::SeqRng::default();
        let card = ApprovalCheckpoint::new(&rng, "b", other, &call, 1, 1_000, 0, vec![]);
        let approvals: &dyn ApprovalStore = &arc;
        approvals.put(&card).unwrap();
        let load = || crate::load_session_history_authoritative(&arc, session, dir.path()).unwrap();
        assert_eq!(load().messages, current);
        approvals.remove(&card.id).unwrap();
        let first = load();
        assert_eq!(load().generation, first.generation, "it is saved once");

        let mut history = first.messages;
        let req = crate::TurnRequest::new(session, "Tell Sam, then build");
        crate::resume::find(&arc, &req, "m1", &mut history, &|_| true).unwrap();
        let told = serde_json::to_string(&history[2].content).unwrap();
        assert!(told.contains("m9"), "{told}");
        assert!(told.contains("may or may not have finished"), "{told}");
    }
}
