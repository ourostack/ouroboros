//! Where each person asked whose ask this agent passed on to another agent.
//!
//! A message to another agent carries a random reference for who asked ([`AskedBy::who`]), and
//! the other agent's answer brings it back. Only this agent knows what it stands for, so the turn
//! that gets the answer can reach the person who waits for it, and learns of no other chat.

use ouro_arc::{ArcStore, Result};
use ouro_core::OsRng;
use ouro_sense_sdk::AskedBy;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const KIND: &str = "askers";

/// Who one reference stands for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Place {
    /// The session they asked in.
    pub session: String,
    /// What tells them from others who ask there.
    pub whose: String,
    /// The `send_message` arguments that reach them, when a message can.
    #[serde(default)]
    pub reply: Option<Value>,
}

/// The reference for `place`: the one it had before, or a new one.
pub(crate) fn who(store: &ArcStore, place: &Place) -> Result<String> {
    for record in store.list(KIND)? {
        let Ok(had) = serde_json::from_value::<Place>(record.body) else {
            continue;
        };
        if had.session == place.session && had.whose == place.whose {
            if had.reply.is_none() && place.reply.is_some() {
                store.put_record(KIND, &record.id, &json!(place))?;
            }
            return Ok(record.id);
        }
    }
    let who = crate::random_hex(&OsRng, 8);
    store.put_record(KIND, &who, &json!(place))?;
    Ok(who)
}

/// Keeps `place` for `who`, a reference another of the agent's machines gave out.
pub(crate) fn learn(store: &ArcStore, who: &str, place: &Place) -> Result<()> {
    if store.get_record(KIND, who)?.is_none() {
        store.put_record(KIND, who, &json!(place))?;
    }
    Ok(())
}

/// Where the person `asked` names asked this agent, unless that is `here`, the session reading it.
pub(crate) fn place(store: &ArcStore, asked: &AskedBy, here: &str) -> Option<Place> {
    let record = store.get_record(KIND, asked.who.as_deref()?).ok()??;
    let place: Place = serde_json::from_value(record.body).ok()?;
    (place.session != here).then_some(place)
}
