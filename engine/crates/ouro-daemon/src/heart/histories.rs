//! What was said on the agent's other copies, joined into the conversations here.
//!
//! Each copy keeps its own histories. One asks another what differs ([`give`]) and joins that in
//! ([`take`]), so any of them can carry on a conversation. Nobody owns a conversation and
//! nothing waits: the store keeps every message's place (`ouro_arc`'s `places`), so copies that
//! have heard the same end up with the same history, and a turn under way saves beside what
//! arrived meanwhile.

use crate::{
    Daemon, load_session_history_authoritative, persist_session_history_cas,
    record_session_id_logged, session_history_path, write_session_history_raw,
};
use ouro_arc::SharedHistory;
use std::collections::HashMap;

/// What this copy has, to ask another one with.
pub fn have(daemon: &Daemon) -> Result<HashMap<String, String>, String> {
    let store = daemon.arc_store().map_err(|e| e.to_string())?;
    store.history_digests()
}

/// The conversations here that differ from what the asker has.
pub fn give(daemon: &Daemon, have: &HashMap<String, String>) -> Result<Vec<SharedHistory>, String> {
    let store = daemon.arc_store().map_err(|e| e.to_string())?;
    store.histories_unlike(have)
}

/// Joins what another copy gave into the histories here.
pub fn take(daemon: &Daemon, given: &[SharedHistory]) -> Result<(), String> {
    let mut wrong = None;
    for one in given {
        if let Err(e) = take_one(daemon, one) {
            wrong = Some(format!("history of `{}`: {e}", one.session));
        }
    }
    wrong.map_or(Ok(()), Err)
}

fn take_one(daemon: &Daemon, given: &SharedHistory) -> Result<(), String> {
    let store = daemon.arc_store().map_err(|e| e.to_string())?;
    let root = daemon.bundle().root();
    let session = given.session.as_str();
    let path = session_history_path(root, session);
    let (sink, clock) = (daemon.sink.as_ref(), daemon.clock());
    // A history that is only a file so far would be hidden by the row this writes.
    let here = load_session_history_authoritative(&store, session, &path)?;
    if here.generation == 0 && !here.messages.is_empty() {
        let said = &here.messages;
        persist_session_history_cas(&store, root, &path, said, session, 0, sink, clock.as_ref())?;
    }
    if let Some(text) = store.join_history(given)? {
        // The file only mirrors the store.
        let _ = write_session_history_raw(&path, &text);
        record_session_id_logged(root, session, sink, clock.as_ref());
    }
    Ok(())
}
