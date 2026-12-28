//! Following a peer that changed its key on purpose.
//!
//! The peer's old key signs a handoff to its new one, and the new key consents. Every message it
//! sends afterwards carries its handoffs inside the seal (`keyHandoffs`), as v1 agents send them.
//! When they lead from a DID that a trusted friend record holds, that record and the peers file
//! move to the new DID, so nobody has to reconnect the two agents. The old DID then belongs to no
//! record, so its key counts for nothing here. The record keeps it as an address only
//! ([`RETIRED_DIDS`]), so what was sent or stored under it still finds the peer.
//!
//! The agent also tells its peers by itself: at each start directly, and at the change itself
//! through the relay ([`tell_through_relay`]). A peer that writes to the old DID before that learns
//! the new one from the refusal, which carries the same handoffs.

use crate::crypto::{
    A2AIdentity, FriendsKind, decode_did_key, format_iso8601_utc_ms, jcs_bytes, message_envelope,
    parse_iso8601_utc_ms, random_id, seal_envelope, x25519_public_from_ed25519,
};
use crate::relay::RelayClient;
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use ouro_core::friend_files::{changed_friend, read_friends};
use ouro_sense_sdk::RETIRED_DIDS;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The envelope field that carries the sender's handoffs, oldest first.
pub const KEY_HANDOFFS_FIELD: &str = "keyHandoffs";

/// Keeps the new key's consent from matching a signature over any other JSON object.
const CONSENT_CONTEXT: &[u8] = b"ourostack-friends/v1/key-successor-consent\0";

/// One signed key change, in the friends format every Ouro agent reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyHandoff {
    pub old_did: String,
    pub new_did: String,
    /// The old key's signature naming the new DID and key.
    pub rotation_proof: String,
    /// The new key's signature consenting to succeed the old DID.
    pub successor_proof: String,
    /// ISO time, exactly as signed.
    pub issued_at: String,
}

impl KeyHandoff {
    pub fn sign(old: &A2AIdentity, new: &A2AIdentity, issued_at: &str) -> Self {
        let sign = |id: &A2AIdentity, bytes: &[u8]| {
            let key = SigningKey::from_bytes(id.ed25519_seed());
            STANDARD.encode(key.sign(bytes).to_bytes())
        };
        let (rotation, consent) = statements(&old.did, &new.did, &new.ed25519_public, issued_at);
        Self {
            old_did: old.did.clone(),
            new_did: new.did.clone(),
            rotation_proof: sign(old, &rotation),
            successor_proof: sign(new, &consent),
            issued_at: issued_at.into(),
        }
    }

    /// When the change was signed, if both keys really signed it.
    fn verified_at(&self) -> Option<u64> {
        let old = decode_did_key(&self.old_did)?;
        let new = decode_did_key(&self.new_did)?;
        let (rotation, consent) = statements(&self.old_did, &self.new_did, &new, &self.issued_at);
        let signed = signed_by(&old, &rotation, &self.rotation_proof)
            && signed_by(&new, &consent, &self.successor_proof);
        signed
            .then(|| parse_iso8601_utc_ms(&self.issued_at))
            .flatten()
    }
}

/// The bytes the old key signs, and the bytes the new key signs.
fn statements(
    old_did: &str,
    new_did: &str,
    new_key: &[u8; 32],
    issued_at: &str,
) -> (Vec<u8>, Vec<u8>) {
    let new_key = STANDARD.encode(new_key);
    let rotation = jcs_bytes(&json!({
        "statement": "key-successor", "successor": new_did, "newKey": new_key, "issuedAt": issued_at,
    }));
    let mut consent = CONSENT_CONTEXT.to_vec();
    consent.extend(jcs_bytes(&json!({
        "statement": "key-successor-consent", "predecessor": old_did, "successor": new_did,
        "newKey": new_key, "issuedAt": issued_at,
    })));
    (rotation, consent)
}

fn signed_by(key: &[u8; 32], bytes: &[u8], signature: &str) -> bool {
    let signature = STANDARD
        .decode(signature)
        .ok()
        .and_then(|raw| <[u8; 64]>::try_from(raw).ok());
    match (VerifyingKey::from_bytes(key), signature) {
        (Ok(key), Some(raw)) => key.verify(bytes, &Signature::from_bytes(&raw)).is_ok(),
        _ => false,
    }
}

/// `<bundle>/a2a/key-handoffs.json`: the handoffs between an agent's own keys, where v1 keeps
/// them too. They are signatures over public keys, so the file holds no secret.
fn own_handoffs_file(bundle: &Path) -> PathBuf {
    bundle.join("a2a").join("key-handoffs.json")
}

/// The agent's own handoffs, oldest first. A damaged file is an error, never "none": without
/// them, peers that missed a key change refuse this agent.
pub fn own_handoffs(bundle: &Path) -> Result<Vec<KeyHandoff>, String> {
    let file = own_handoffs_file(bundle);
    let bad = |e: String| format!("cannot read `{}`: {e}", file.display());
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(bad(e.to_string())),
    };
    let mut value: Value = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    serde_json::from_value(value[KEY_HANDOFFS_FIELD].take()).map_err(|e| bad(e.to_string()))
}

/// Signs the handoff from the agent's key `old` to `new` and keeps it in the bundle.
pub fn keep_own_handoff(
    bundle: &Path,
    old: &A2AIdentity,
    new: &A2AIdentity,
    now_ms: u64,
) -> Result<(), String> {
    let mut kept = own_handoffs(bundle)?;
    // Peers refuse a chain dated out of order, so a clock set back must not date this one early.
    let last = kept
        .iter()
        .filter_map(|h| parse_iso8601_utc_ms(&h.issued_at))
        .max();
    let at = last.map_or(now_ms, |last| now_ms.max(last + 1));
    kept.push(KeyHandoff::sign(old, new, &format_iso8601_utc_ms(at)));
    let file = own_handoffs_file(bundle);
    let text = format!("{:#}\n", json!({ KEY_HANDOFFS_FIELD: kept }));
    let tmp = file.with_extension("json.tmp");
    let write = || {
        std::fs::create_dir_all(bundle.join("a2a"))?;
        let mut out = std::fs::File::create(&tmp)?;
        out.write_all(text.as_bytes())?;
        // On disk before the old key goes: nothing could sign this again.
        out.sync_all()?;
        std::fs::rename(&tmp, &file)
    };
    write().map_err(|e| format!("cannot write `{}`: {e}", file.display()))
}

/// Leaves the agent's handoffs at the relay for each of `peers`, sealed by its `new` key. A peer's
/// inbox takes messages only from DIDs the peer lists, so it is the `old` key that is let in, and
/// this is the last moment there is one. Returns each peer it couldn't leave them for, and why.
pub fn tell_through_relay<'a>(
    relay: &str,
    old: &A2AIdentity,
    new: &A2AIdentity,
    handoffs: &[KeyHandoff],
    peers: impl Iterator<Item = &'a String>,
) -> Result<Vec<(String, String)>, String> {
    let relay = RelayClient::new(relay, old)?;
    let mut news = message_envelope(&new.did, "", ouro_sense_sdk::now_ms());
    news[KEY_HANDOFFS_FIELD] = json!(handoffs);
    let tell = |did: &str| {
        let key = decode_did_key(did).and_then(|key| x25519_public_from_ed25519(&key));
        let key = key.ok_or("its DID is not a valid Ed25519 did:key")?;
        let sealed = seal_envelope(&news, FriendsKind::Message, new, did, &key)?;
        // Not made from the DIDs: the relay could then check a guess at who is writing.
        relay.send(did, &random_id()?, &sealed).map_err(|e| e.why)
    };
    let untold = peers.filter_map(|did| Some((did.clone(), tell(did).err()?)));
    Ok(untold.collect())
}

/// The files that say who a peer is.
#[derive(Debug, Clone)]
pub struct PeerFiles {
    /// The agent's bundle, whose `friends/` holds the records.
    pub bundle: PathBuf,
    pub peers_file: Option<PathBuf>,
}

/// Why a handoff from a known peer was not followed.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum NotFollowed {
    #[error("{0}")]
    Refused(String),
    /// It is good, and following it later may work.
    #[error("{0}")]
    Unsaved(String),
}

/// Moves the peer that signs as `did` to that DID when the handoffs it `carried` lead there from
/// a DID a trusted friend record holds. Returns the DID it moved from; `None` when there is
/// nothing to follow.
pub fn follow(
    files: &PeerFiles,
    did: &str,
    carried: &Value,
) -> Result<Option<String>, NotFollowed> {
    let refused = |why: &str| Err(NotFollowed::Refused(why.into()));
    // By the DID each leads to: anyone may have sent these, in any number.
    let handoffs: HashMap<String, KeyHandoff> = carried
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|h| KeyHandoff::deserialize(h).ok())
        .map(|h| (h.new_did.clone(), h))
        .collect();
    if handoffs.is_empty() {
        return Ok(None);
    }
    let records = read_friends(&files.bundle.join("friends"));
    let records: Vec<_> = (records.into_iter())
        .filter_map(|(file, record)| Some((file, record.ok()?)))
        .collect();
    let holder = |did: &str| records.iter().find(|(_, record)| holds(record, did));
    let mut chain: Vec<&KeyHandoff> = Vec::new();
    let mut current = did;
    let (file, record) = loop {
        let Some(step) = handoffs.get(current) else {
            return Ok(None);
        };
        chain.push(step);
        if let Some(found) = holder(&step.old_did) {
            break found;
        }
        // Every handoff used and still nobody known: they lead round in a circle.
        if chain.len() == handoffs.len() {
            return Ok(None);
        }
        current = &step.old_did;
    };
    // Below Friend a new key is a new acquaintance: only a trusted peer is followed.
    if !trusted(record) {
        return Ok(None);
    }
    if let Some((_, own)) = holder(did) {
        // Already a trusted peer under this DID, perhaps linked by hand: never merge the two.
        return if trusted(own) {
            Ok(None)
        } else {
            let id = own["id"].as_str().unwrap_or_default();
            refused(&format!("friend record `{id}` already holds the new DID"))
        };
    }
    let mut last = 0;
    for step in chain.iter().rev() {
        match step.verified_at() {
            None => return refused("a handoff signature does not check out"),
            Some(at) if at <= last => {
                return refused("a handoff is dated out of order");
            }
            Some(at) => last = at,
        }
    }
    let old = chain.last().map_or(did, |h| h.old_did.as_str());
    // The record goes last: until it moves, the peer's next message tries both again.
    if let Some(peers) = files.peers_file.as_deref().filter(|f| f.exists()) {
        edit(peers, did, |value| {
            let list = if value.is_array() {
                &mut *value
            } else {
                &mut value["peers"]
            };
            // Someone added the new key by hand: the old one must not stay beside it.
            if let Some(list) = list.as_array_mut()
                && list.iter().any(|peer| peer["did"] == did)
            {
                list.retain(|peer| peer["did"] != old);
            }
            replace(value, old, did);
        })?;
    }
    edit(file, did, |record| {
        for field in ["externalIds", "agentMeta"] {
            if let Some(part) = record.get_mut(field) {
                replace(part, old, did);
            }
        }
        // An address from here on, and never again who a message is from.
        if !record[RETIRED_DIDS].is_object() {
            record[RETIRED_DIDS] = json!({});
        }
        record[RETIRED_DIDS][old] = did.into();
    })?;
    Ok(Some(old.to_owned()))
}

/// Whether the daemon would take a message signed by `did` as this record's.
fn holds(record: &Value, did: &str) -> bool {
    record["externalIds"].as_array().is_some_and(|ids| {
        ids.iter().any(|id| {
            matches!(id["provider"].as_str(), Some("a2a" | "a2a-agent")) && id["externalId"] == did
        })
    })
}

fn trusted(record: &Value) -> bool {
    let level = record.get("trustLevel").or_else(|| record.get("trust"));
    matches!(level.and_then(Value::as_str), Some("family" | "friend"))
}

/// Makes `change` to the JSON in `file`, on the way to the DID `new`.
fn edit(file: &Path, new: &str, change: impl Fn(&mut Value)) -> Result<(), NotFollowed> {
    let failed = |e: String| {
        NotFollowed::Unsaved(format!("cannot move `{}` to `{new}`: {e}", file.display()))
    };
    let text = std::fs::read_to_string(file).map_err(|e| failed(e.to_string()))?;
    // Two copies' records merged by git are changed alike, as one change, so they still join.
    let rows: Vec<Value> = match serde_json::from_str(&text) {
        Ok(value) => vec![value],
        Err(e) => (text.trim().lines())
            .map(|line| serde_json::from_str(line).ok())
            .map(|row| row.filter(|row: &Value| row.get("_sync").is_some()))
            .collect::<Option<_>>()
            .ok_or_else(|| failed(e.to_string()))?,
    };
    let mut changed = rows.clone();
    changed.iter_mut().for_each(change);
    if changed == rows {
        return Ok(());
    }
    let copy = ouro_core::random_hex(&ouro_core::OsRng, 16);
    let text: String = (rows.iter().zip(changed))
        .map(|(was, now)| changed_friend(was, now, &copy))
        .collect();
    replace_file(file, &text).map_err(|e| failed(e.to_string()))
}

/// Puts `text` in `file` in one step, as private as the file was.
pub(crate) fn replace_file(file: &Path, text: &str) -> std::io::Result<()> {
    let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, "")
        .and_then(|()| match std::fs::metadata(file) {
            Ok(was) => std::fs::set_permissions(&tmp, was.permissions()),
            Err(_) => Ok(()),
        })
        .and_then(|()| std::fs::write(&tmp, text))
        .and_then(|()| std::fs::rename(&tmp, file))
}

fn replace(value: &mut Value, old: &str, new: &str) {
    match value {
        Value::String(text) if text == old => *text = new.into(),
        Value::Array(items) => items.iter_mut().for_each(|v| replace(v, old, new)),
        Value::Object(map) => map.values_mut().for_each(|v| replace(v, old, new)),
        _ => {}
    }
}
