//! What was said on the agent's other copies, joined into the conversations here.
//!
//! Each copy keeps its own histories. One asks another what it lacks ([`give`]) and joins that in
//! ([`take`]), so any of them can carry on a conversation. Every message either copy has is kept
//! once. Where both went on, their turns are put in the order they happened, whole, so a tool
//! call stays with its result, and both copies arrive at the same history.
//!
//! What a copy last took from another is kept beside the history. By it, a message the other has
//! since dropped (a trim) is told from one it never had. A copy that starts again with nothing
//! has dropped nothing.

use crate::recent_exchange::evidence_of;
use crate::{
    Daemon, load_session_history_authoritative, record_session_id_logged, session_history_path,
    sha256_hex, write_session_history_raw,
};
use ouro_arc::OutboundHistoryCommit;
use ouro_core::{ContentBlock, Message, Role};
use ouro_mind::prompt::turn_context_of;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::TryLockError;

/// One conversation as another copy has it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Given {
    pub session: String,
    /// Of the history as it is stored there; it says whether that changed since.
    pub digest: String,
    pub messages: Vec<Message>,
}

/// What was last taken from another copy for one conversation.
#[derive(Default, Serialize, Deserialize)]
struct Taken {
    digest: String,
    keys: Vec<String>,
}

/// The conversations here that differ from what the asker has: `have` is the digest it last took
/// of each ([`had`]).
pub fn give(daemon: &Daemon, have: &HashMap<String, String>) -> Result<Vec<Given>, String> {
    let store = daemon.arc_store().map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for (session, body) in store.session_histories().map_err(|e| e.to_string())? {
        let digest = sha256_hex(body.as_bytes());
        if have.get(&session) == Some(&digest) {
            continue;
        }
        let mut messages: Vec<Message> =
            serde_json::from_str(&body).map_err(|e| format!("history of `{session}`: {e}"))?;
        // A call without its result yet goes with it, next time.
        if messages.last().is_some_and(calls) {
            messages.pop();
        }
        out.push(Given {
            session,
            digest,
            messages,
        });
    }
    Ok(out)
}

/// What to send [`give`] on the copy `from`.
pub fn had(daemon: &Daemon, from: &str) -> Result<HashMap<String, String>, String> {
    let store = daemon.arc_store().map_err(|e| e.to_string())?;
    let taken = store.histories_taken(from).map_err(|e| e.to_string())?;
    Ok(taken
        .into_iter()
        .filter_map(|(session, body)| {
            let taken: Taken = serde_json::from_str(&body).ok()?;
            Some((session, taken.digest))
        })
        .collect())
}

/// Joins what the copy `from` gave into the histories here, and returns how many conversations
/// it is done with. One with a turn or an approval under way is left as it is: the next
/// round finds it again.
pub fn take(daemon: &Daemon, from: &str, given: &[Given]) -> Result<usize, String> {
    let mut taken = 0;
    let mut wrong = None;
    for one in given {
        match take_one(daemon, from, one) {
            Ok(done) => taken += usize::from(done),
            Err(e) => wrong = Some(format!("history of `{}`: {e}", one.session)),
        }
    }
    wrong.map_or(Ok(taken), Err)
}

fn take_one(daemon: &Daemon, from: &str, given: &Given) -> Result<bool, String> {
    let store = daemon.arc_store().map_err(|e| e.to_string())?;
    let session = daemon.canonical_session(&given.session).into_owned();
    let turns = daemon.session_lock(&session);
    let _here = match turns.try_lock() {
        Ok(here) => here,
        Err(TryLockError::Poisoned(p)) => p.into_inner(),
        Err(TryLockError::WouldBlock) => return Ok(false),
    };
    let root = daemon.bundle().root();
    let path = session_history_path(root, &session);
    let here = load_session_history_authoritative(&store, &session, &path)?;
    let before: Taken = store
        .history_taken(from, &given.session)
        .map_err(|e| e.to_string())?
        .and_then(|body| serde_json::from_str(&body).ok())
        .unwrap_or_default();
    if let Some(joined) = join(&before.keys, &here.messages, &given.messages) {
        if here.messages.last().is_some_and(calls) {
            return Ok(false);
        }
        let text = serde_json::to_string(&joined).map_err(|e| e.to_string())?;
        let saved = store.put_session_history_blob_cas_if_no_active_approval(
            &session,
            &text,
            here.generation,
        )?;
        if !matches!(saved, OutboundHistoryCommit::Committed { .. }) {
            return Ok(false);
        }
        // The file only mirrors the store.
        let _ = write_session_history_raw(&path, &text);
        record_session_id_logged(
            root,
            &session,
            daemon.sink.as_ref(),
            daemon.clock().as_ref(),
        );
    }
    let now = Taken {
        digest: given.digest.clone(),
        keys: keys(&given.messages),
    };
    let now = serde_json::to_string(&now).map_err(|e| e.to_string())?;
    store
        .put_history_taken(from, &given.session, &now)
        .map_err(|e| e.to_string())?;
    Ok(true)
}

fn calls(message: &Message) -> bool {
    message.role == Role::Assistant && message.has_tool_use()
}

/// Whether a person, or the harness, speaks here, as opposed to a tool's result coming back.
fn speaks(message: &Message) -> bool {
    let result = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { .. });
    message.role == Role::User && !message.content.iter().any(result)
}

/// What each message is known by: what it says and, since "Done." is said often, what it
/// answers. Whether it was taken out of the conversation is no part of it.
fn keys(messages: &[Message]) -> Vec<String> {
    let mut asked = String::new();
    let mut out = Vec::with_capacity(messages.len());
    for message in messages {
        let mut bare = message.clone();
        bare.removed = None;
        let mut text = serde_json::to_string(&bare).unwrap_or_default();
        if !speaks(message) {
            text.push_str(&asked);
        }
        let key = sha256_hex(text.as_bytes());
        if speaks(message) {
            asked.clone_from(&key);
        }
        out.push(key);
    }
    out
}

/// What a side dropped of `before`: what it lacks from ahead of something it still has.
fn dropped<'k>(before: &'k [String], side: &HashSet<&str>) -> HashSet<&'k str> {
    let last = before.iter().rposition(|k| side.contains(k.as_str()));
    before[..last.unwrap_or(0)]
        .iter()
        .map(String::as_str)
        .filter(|k| !side.contains(k))
        .collect()
}

/// `mine` with what `theirs` adds to it, or `None` when that is nothing. `before` is what they
/// had when last asked.
fn join(before: &[String], mine: &[Message], theirs: &[Message]) -> Option<Vec<Message>> {
    let (my_keys, their_keys) = (keys(mine), keys(theirs));
    let i_have: HashSet<&str> = my_keys.iter().map(String::as_str).collect();
    let they_have: HashSet<&str> = their_keys.iter().map(String::as_str).collect();
    let (i_dropped, they_dropped) = (dropped(before, &i_have), dropped(before, &they_have));
    let mine = pick(mine, &my_keys, &they_dropped);
    let theirs = pick(theirs, &their_keys, &i_dropped);
    if mine.len() == my_keys.len() && theirs.iter().all(|(k, _)| i_have.contains(k)) {
        return None;
    }
    // With nothing of its own to add, this copy follows the other in what was taken out too.
    let follow = mine.iter().all(|(k, _)| they_have.contains(k));
    let places: HashMap<&str, usize> = mine.iter().enumerate().map(|(i, (k, _))| (*k, i)).collect();
    let mut out: Vec<Message> = Vec::with_capacity(mine.len().max(theirs.len()));
    let (mut next, mut new) = (0, Vec::new());
    for (key, message) in theirs {
        match places.get(key) {
            None => new.push((key, message)),
            Some(&place) if place >= next => {
                in_order(&mut out, &mine[next..place], &std::mem::take(&mut new));
                out.push(if follow { message } else { mine[place].1 }.clone());
                next = place + 1;
            }
            // Already in, further up.
            Some(_) => {}
        }
    }
    in_order(&mut out, &mine[next..], &new);
    Some(out)
}

type Keyed<'m> = (&'m str, &'m Message);

fn pick<'m>(messages: &'m [Message], keys: &'m [String], out: &HashSet<&str>) -> Vec<Keyed<'m>> {
    let all = keys.iter().map(String::as_str).zip(messages);
    all.filter(|(k, _)| !out.contains(k)).collect()
}

/// Adds what each copy said between the same two messages: turn by turn, as they happened.
fn in_order(out: &mut Vec<Message>, mine: &[Keyed<'_>], theirs: &[Keyed<'_>]) {
    let mut turns = turns(mine);
    turns.extend(self::turns(theirs));
    if !mine.is_empty() && !theirs.is_empty() {
        turns.sort_by_key(|(at, turn)| (*at, turn[0].0));
    }
    out.extend(
        turns
            .iter()
            .flat_map(|(_, turn)| turn.iter())
            .map(|(_, m)| (*m).clone()),
    );
}

/// The turns in `said`, each with when it began. What comes before the first belongs to the
/// message ahead of it, so it stays first.
fn turns<'k, 'm>(said: &'k [Keyed<'m>]) -> Vec<(Option<u64>, &'k [Keyed<'m>])> {
    let began = |m: &Message| turn_context_of(m).and_then(|c| evidence_of(c).0);
    let mut starts: Vec<(usize, Option<u64>)> = Vec::new();
    for (i, (_, message)) in said.iter().enumerate() {
        match began(message) {
            Some(at) => starts.push((i, Some(at))),
            None if i == 0 => starts.push((0, speaks(message).then_some(0))),
            None if starts.last().is_some_and(|s| s.1.is_none()) && speaks(message) => {
                starts.push((i, Some(0)));
            }
            None => {}
        }
    }
    let ends = starts.iter().skip(1).map(|s| s.0).chain([said.len()]);
    let ends: Vec<usize> = ends.collect();
    let turns = starts.iter().zip(ends);
    turns
        .map(|(&(from, at), to)| (at, &said[from..to]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(at: u32, asked: &str) -> Vec<Message> {
        let time = crate::format_utc_iso8601(u64::from(at) * 60_000);
        let user = ouro_mind::prompt::attach_turn_context(
            &Message::user_text(asked),
            &format!("time_utc: {time}"),
        );
        vec![user, Message::assistant_text("Done.")]
    }

    fn chat(turns: &[(u32, &str)]) -> Vec<Message> {
        turns
            .iter()
            .flat_map(|(at, asked)| turn(*at, asked))
            .collect()
    }

    #[test]
    fn a_copy_with_less_gets_the_rest_and_one_with_all_gets_nothing() {
        let (all, less) = (chat(&[(1, "a"), (2, "b")]), chat(&[(1, "a")]));
        assert_eq!(join(&[], &less, &all).as_ref(), Some(&all));
        assert_eq!(join(&[], &[], &all).as_ref(), Some(&all));
        assert_eq!(join(&[], &all, &less), None);
        assert_eq!(join(&[], &all, &all), None);
    }

    #[test]
    fn copies_that_both_went_on_arrive_at_the_same_history_in_the_order_it_happened() {
        let start = chat(&[(1, "start")]);
        let mine = chat(&[(1, "start"), (2, "mine"), (5, "mine again")]);
        let theirs = chat(&[(1, "start"), (3, "theirs")]);
        let before = keys(&start);
        let both = chat(&[(1, "start"), (2, "mine"), (3, "theirs"), (5, "mine again")]);
        assert_eq!(join(&before, &mine, &theirs).as_ref(), Some(&both));
        assert_eq!(join(&before, &theirs, &mine).as_ref(), Some(&both));
        // The one that joined first is asked next: nothing is said twice.
        assert_eq!(join(&before, &theirs, &both).as_ref(), Some(&both));
        assert_eq!(join(&keys(&theirs), &both, &both), None);
    }

    #[test]
    fn what_a_copy_sent_on_its_own_stays_behind_the_message_it_followed() {
        let start = chat(&[(1, "start")]);
        let with = |more: Message| [start.clone(), vec![more]].concat();
        let sent = with(Message::assistant_text("sent").with_proactive_outbound());
        let note = with(Message::user_text("a note"));
        let one = join(&keys(&start), &sent, &note).unwrap();
        assert_eq!(join(&keys(&start), &note, &sent).as_ref(), Some(&one));
        assert_eq!(
            one,
            [sent.clone(), vec![Message::user_text("a note")]].concat()
        );
        assert_eq!(join(&keys(&note), &sent, &one).as_ref(), Some(&one));
        assert_eq!(join(&keys(&sent), &one, &sent), None);
    }

    #[test]
    fn what_one_copy_trimmed_goes_on_the_other_and_does_not_come_back() {
        let old = chat(&[(1, "a"), (2, "b")]);
        let trimmed = chat(&[(2, "b"), (3, "c")]);
        assert_eq!(join(&keys(&old), &old, &trimmed).as_ref(), Some(&trimmed));
        assert_eq!(join(&keys(&old), &trimmed, &old), None);
    }

    #[test]
    fn a_copy_that_starts_again_with_nothing_costs_the_other_nothing() {
        let old = chat(&[(1, "a"), (2, "b")]);
        let reborn = chat(&[(3, "c")]);
        let all = chat(&[(1, "a"), (2, "b"), (3, "c")]);
        assert_eq!(join(&keys(&old), &old, &reborn).as_ref(), Some(&all));
    }

    #[test]
    fn a_message_taken_out_there_is_out_here_once_that_copy_goes_on() {
        let mine = chat(&[(1, "a")]);
        let mut theirs = chat(&[(1, "a"), (2, "b")]);
        theirs[0].removed = Some("refused".into());
        assert_eq!(join(&keys(&mine), &mine, &theirs).as_ref(), Some(&theirs));
    }

    #[test]
    fn a_conversation_with_a_turn_or_a_call_under_way_is_left_for_the_next_round() {
        let dir = tempfile::tempdir().unwrap();
        let open = |name: &str| {
            let root = dir.path().join(name);
            std::fs::create_dir_all(root.join("psyche")).unwrap();
            std::fs::write(root.join("psyche/SOUL.md"), "I answer.").unwrap();
            let lane = r#"{"provider": "synthetic", "model": "m1"}"#;
            let agent = format!(r#"{{"name": "a", "outward": {lane}, "inner": {lane}}}"#);
            std::fs::write(root.join("agent.json"), agent).unwrap();
            Daemon::open(&root).unwrap()
        };
        let (here, there) = (open("here.ouro"), open("there.ouro"));
        let all = chat(&[(1, "a"), (2, "b")]);
        there.save_history_cas("chat", &all, 0).unwrap();
        let ask = || give(&there, &had(&here, "there").unwrap()).unwrap();

        let turns = here.session_lock("chat");
        let turn = turns.lock().unwrap();
        assert_eq!(take(&here, "there", &ask()).unwrap(), 0);
        drop(turn);

        let mut calling = chat(&[(1, "a")]);
        calling.push(Message::assistant(vec![ContentBlock::ToolUse {
            id: "call-1".into(),
            name: "look".into(),
            input: serde_json::json!({}),
        }]));
        let at = here.save_history_cas("chat", &calling, 0).unwrap();
        assert_eq!(take(&here, "there", &ask()).unwrap(), 0);
        assert_eq!(here.load_history("chat").unwrap(), calling);

        here.save_history_cas("chat", &calling[..2], at).unwrap();
        assert_eq!(take(&here, "there", &ask()).unwrap(), 1);
        assert_eq!(here.load_history("chat").unwrap(), all);
        assert!(ask().is_empty(), "nothing changed there since");

        // An unanswered call stays with the copy that made it.
        there.save_history_cas("chat", &calling, 1).unwrap();
        assert_eq!(ask()[0].messages, calling[..2]);
    }
}
