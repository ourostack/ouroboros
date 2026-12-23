//! Following a peer that changed its key on purpose.
//!
//! The peer's old key signs a handoff to its new one, and the new key consents. Every message it
//! sends afterwards carries its handoffs inside the seal (`keyHandoffs`), as v1 agents send them.
//! When they lead from a DID that a trusted friend record holds, that record and the peers file
//! move to the new DID, so nobody has to reconnect the two agents. The old DID then belongs to no
//! record, so its key counts for nothing here.

use crate::crypto::{A2AIdentity, decode_did_key, jcs_bytes, parse_iso8601_utc_ms};
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The envelope field that carries the sender's handoffs, oldest first.
pub const KEY_HANDOFFS_FIELD: &str = "keyHandoffs";

/// friends' `MAX_ROTATION_HOPS`, so v1 and v2 follow the same peers: how many key changes one
/// message may carry a peer across.
const MAX_HOPS: usize = 16;

/// friends' `ROTATION_CLOCK_SKEW_MS`, so v1 and v2 agree: how far ahead a peer's clock may run.
const MAX_FUTURE_SKEW_MS: u64 = 2 * 60 * 1000;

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

/// The files that say who a peer is.
#[derive(Debug, Clone)]
pub struct PeerFiles {
    /// The agent's bundle, whose `friends/` holds the records.
    pub bundle: PathBuf,
    pub peers_file: Option<PathBuf>,
}

/// Moves the peer that signs as `did` to that DID when the handoffs it `carried` lead there from
/// a DID a trusted friend record holds. Returns the DID it moved from; `None` when there is
/// nothing to follow. `Err` says why a handoff from a known peer was not followed.
pub fn follow(
    files: &PeerFiles,
    did: &str,
    carried: &Value,
    now_ms: u64,
) -> Result<Option<String>, String> {
    let handoffs: Vec<KeyHandoff> = carried
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|h| KeyHandoff::deserialize(h).ok())
        .collect();
    if handoffs.is_empty() {
        return Ok(None);
    }
    let records = read_records(&files.bundle.join("friends"));
    let holder = |did: &str| records.iter().find(|(_, record)| holds(record, did));
    let mut chain: Vec<&KeyHandoff> = Vec::new();
    let mut current = did;
    let (file, record) = loop {
        let Some(step) = handoffs.iter().find(|h| h.new_did == current) else {
            return Ok(None);
        };
        chain.push(step);
        if let Some(found) = holder(&step.old_did) {
            break found;
        }
        if chain.len() == MAX_HOPS {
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
            Err(format!(
                "friend record `{}` already holds the new DID",
                own["id"].as_str().unwrap_or_default()
            ))
        };
    }
    let mut last = 0;
    for step in chain.iter().rev() {
        match step.verified_at() {
            None => return Err("a handoff signature does not check out".into()),
            Some(at) if at <= last || at > now_ms.saturating_add(MAX_FUTURE_SKEW_MS) => {
                return Err("a handoff is dated out of order or in the future".into());
            }
            Some(at) => last = at,
        }
    }
    let old = chain.last().map_or(did, |h| h.old_did.as_str());
    // The record goes last: until it moves, the peer's next message tries both again.
    if let Some(peers) = &files.peers_file {
        move_in_file(peers, &[], old, did)?;
    }
    move_in_file(file, &["externalIds", "agentMeta"], old, did)?;
    Ok(Some(old.to_owned()))
}

fn read_records(dir: &Path) -> Vec<(PathBuf, Value)> {
    let mut records: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .filter_map(|path| {
            let text = std::fs::read_to_string(&path).ok()?;
            Some((path, serde_json::from_str(&text).ok()?))
        })
        .collect();
    records.sort_by(|a, b| a.0.cmp(&b.0));
    records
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

/// Replaces `old` with `new` wherever it is a whole value under `fields` (the whole file when
/// empty). A peers file that lists `new` already is left as it is: listing it twice would stop
/// the sense from starting.
fn move_in_file(file: &Path, fields: &[&str], old: &str, new: &str) -> Result<(), String> {
    let failed = |e: String| format!("cannot move `{}` to the new DID: {e}", file.display());
    let text = std::fs::read_to_string(file).map_err(|e| failed(e.to_string()))?;
    let mut value: Value = serde_json::from_str(&text).map_err(|e| failed(e.to_string()))?;
    if fields.is_empty() {
        if text.contains(new) || !text.contains(old) {
            return Ok(());
        }
        replace(&mut value, old, new);
    } else {
        for field in fields {
            if let Some(part) = value.get_mut(*field) {
                replace(part, old, new);
            }
        }
    }
    let text = serde_json::to_string_pretty(&value).map_err(|e| failed(e.to_string()))?;
    let mode = std::fs::metadata(file).map_err(|e| failed(e.to_string()))?;
    let tmp = file.with_extension("json.tmp");
    // The peers file can hold relay credentials, so the copy is as private before it is filled.
    std::fs::write(&tmp, "")
        .and_then(|()| std::fs::set_permissions(&tmp, mode.permissions()))
        .and_then(|()| std::fs::write(&tmp, text + "\n"))
        .and_then(|()| std::fs::rename(&tmp, file))
        .map_err(|e| failed(e.to_string()))
}

fn replace(value: &mut Value, old: &str, new: &str) {
    match value {
        Value::String(text) if text == old => *text = new.into(),
        Value::Array(items) => items.iter_mut().for_each(|v| replace(v, old, new)),
        Value::Object(map) => map.values_mut().for_each(|v| replace(v, old, new)),
        _ => {}
    }
}
