//! The DIDs an agent signed with before it changed its key, which its friend record keeps.

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// The friend record field that maps each DID the agent retired to the one it signed with next.
/// They are addresses, never proof of who is writing: a retired key is nobody's.
pub const RETIRED_DIDS: &str = "retiredDids";

/// The key changes the records in the folder `friends` keep, old DID to next, and the DIDs those
/// records are known by today. A DID in use is not retired, whatever a record says.
fn changes(friends: &Path) -> (BTreeMap<String, String>, Vec<String>) {
    let mut next = BTreeMap::new();
    let mut held = Vec::new();
    for entry in std::fs::read_dir(friends).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let record: Value = serde_json::from_str(&text).unwrap_or_default();
        let ids = record["externalIds"].as_array().into_iter().flatten();
        held.extend(ids.filter_map(|id| id["externalId"].as_str().map(str::to_owned)));
        let retired = record[RETIRED_DIDS].as_object().into_iter().flatten();
        next.extend(retired.filter_map(|(old, new)| Some((old.clone(), new.as_str()?.into()))));
    }
    next.retain(|old, _| !held.contains(old));
    (next, held)
}

/// The DID that the agent `did` once was signs with now, by the records in the folder `friends`.
pub fn current_did(friends: &Path, did: &str) -> Option<String> {
    let (mut next, held) = changes(friends);
    let mut now = next.remove(did)?;
    // Each change is used once, so a record that leads round in a circle ends too.
    while let Some(newer) = next.remove(&now) {
        now = newer;
    }
    held.contains(&now).then_some(now)
}

/// The DIDs the agent `did` signed with before, newest first.
pub fn past_dids(friends: &Path, did: &str) -> Vec<String> {
    let (mut next, _) = changes(friends);
    let mut past: Vec<String> = Vec::new();
    loop {
        let now = past.last().map_or(did, String::as_str);
        let Some(old) = (next.iter().find(|(_, new)| *new == now)).map(|(old, _)| old.clone())
        else {
            return past;
        };
        next.remove(&old);
        past.push(old);
    }
}
