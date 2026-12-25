//! The peer directory: which agents this one can message over A2A, and how to reach them.
//! Without it a peer's message arrives but the reply has nowhere to go.
//!
//! Loaded from `--peers-file`, or from `<state>/senses/a2a/peers.json` when that file exists:
//!
//! ```json
//! {"relay": "https://relay.example", "peers": [
//!   {"name": "Research assistant", "did": "did:key:z6Mk...", "url": "https://peer.example/a2a"},
//!   {"name": "Travel assistant", "did": "did:key:z6Mk..."}
//! ]}
//! ```
//!
//! `relay` is written by `sense-a2a join-relay`; a peer without a `url` is reached through it. A
//! bare list of peers works too, and snake_case keys are accepted. `name` is a label for people.

use crate::crypto::decode_did_key;
use crate::sense::PeerEndpoint;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PeerRecord {
    #[serde(alias = "peerDid", alias = "peer_did")]
    did: String,
    /// A label for people; delivery never uses it.
    #[serde(default)]
    name: Option<String>,
    #[serde(default, alias = "directUrl", alias = "direct_url")]
    url: Option<String>,
    /// Read by earlier builds, which never used them: a file that has them still loads.
    #[serde(default, rename = "relayHandle", alias = "relay_handle")]
    _relay_handle: serde::de::IgnoredAny,
    #[serde(
        default,
        rename = "relaySendCredential",
        alias = "relay_send_credential"
    )]
    _relay_send_credential: serde::de::IgnoredAny,
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Accepts https, and plain http to this machine.
pub(crate) fn check_url(raw: &str) -> Result<(), String> {
    let url = url::Url::parse(raw).map_err(|e| format!("url `{raw}` is not valid: {e}"))?;
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    match url.scheme() {
        "https" => Ok(()),
        "http" if loopback => Ok(()),
        "http" => Err(format!(
            "url `{raw}` is plain http; use https (plain http is allowed only on this machine)"
        )),
        other => Err(format!("url `{raw}` uses `{other}`; use https")),
    }
}

/// Loads the peer directory, keyed by DID. Fails on anything that would make a peer
/// unreachable without saying so: a DID that is not an Ed25519 `did:key`, a duplicate, a bad
/// URL, or a peer with no URL when there is no relay.
pub fn load_peers_file(path: &Path) -> Result<HashMap<String, PeerEndpoint>, String> {
    let at = path.display();
    let has_relay = relay_in(path)?.is_some();
    let list = match read(path)? {
        Value::Object(mut map) => map.remove("peers").ok_or_else(|| {
            format!("peers file `{at}` needs a list of peers, or {{\"peers\": [...]}}")
        })?,
        other => other,
    };
    let records: Vec<PeerRecord> =
        serde_json::from_value(list).map_err(|e| format!("peers file `{at}`: {e}"))?;
    let mut peers = HashMap::new();
    for record in records {
        let did = record.did.trim().to_string();
        let bad = |why: String| format!("peers file `{at}`: peer `{did}` {why}");
        if decode_did_key(&did).is_none() {
            return Err(bad("is not an Ed25519 did:key".into()));
        }
        let direct_url = non_empty(record.url);
        if let Some(url) = &direct_url {
            check_url(url).map_err(bad)?;
        }
        if direct_url.is_none() && !has_relay {
            return Err(bad(
                "has no url and the file names no relay, so nothing can reach it".into(),
            ));
        }
        let peer = PeerEndpoint {
            peer_did: did.clone(),
            name: non_empty(record.name),
            direct_url,
        };
        if peers.insert(did.clone(), peer).is_some() {
            return Err(bad("is listed twice".into()));
        }
    }
    Ok(peers)
}

fn read(path: &Path) -> Result<Value, String> {
    let at = path.display();
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read peers file `{at}`: {}", e.kind()))?;
    serde_json::from_str(&text).map_err(|e| format!("peers file `{at}` is not valid JSON: {e}"))
}

/// The relay the peers file names.
pub fn relay_in(path: &Path) -> Result<Option<String>, String> {
    match read(path)?.get("relay") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(url)) => Ok(non_empty(Some(url.clone()))),
        Some(_) => Err(format!(
            "peers file `{}`: `relay` must be the relay's URL",
            path.display()
        )),
    }
}

/// Names `relay` in the peers file, made if there is none, or takes the relay out of it. The
/// peers stay as they are.
pub fn set_relay(path: &Path, relay: Option<&str>) -> Result<(), String> {
    let mut file = if path.exists() {
        read(path)?
    } else {
        Value::Array(Vec::new())
    };
    if file.is_array() {
        file = serde_json::json!({ "peers": file });
    }
    if !file.is_object() {
        return Err(format!("peers file `{}` holds no peers", path.display()));
    }
    file["relay"] = relay.into();
    let failed = |e: std::io::Error| format!("cannot write `{}`: {e}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    crate::handoff::replace_file(path, &format!("{file:#}\n")).map_err(failed)
}

/// Where the peer directory lives in a bundle's state directory.
pub fn peers_file_in(state_dir: &Path) -> PathBuf {
    state_dir.join("senses").join("a2a").join("peers.json")
}

/// Where the daemon leaves the board its Family peers get with each message, beside the peers.
pub fn board_file_in(peers_file: &Path) -> PathBuf {
    peers_file.with_file_name("board.json")
}

/// The board the daemon left for `did`, if it left one.
pub fn board_for(file: &Path, did: &str) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(file).ok()?;
    let mut left: serde_json::Value = serde_json::from_str(&text).ok()?;
    let board = left["boards"].get_mut(did)?.take();
    board.is_object().then_some(board)
}

/// The bundle state directory, worked out from the daemon's own layout: the token at
/// `<bundle>/state/sense-tokens/<sense>.token`, or the socket at `<bundle>/state/sense.sock`.
pub fn bundle_state_dir(token_file: Option<&Path>, socket: Option<&Path>) -> Option<PathBuf> {
    let named = |p: &Path, name: &str| p.file_name().is_some_and(|n| n == name);
    let state = |p: &Path| named(p, "state").then(|| p.to_path_buf());
    let from_token = token_file
        .and_then(Path::parent)
        .filter(|dir| named(dir, "sense-tokens"))
        .and_then(Path::parent)
        .and_then(state);
    from_token.or_else(|| {
        socket
            .filter(|s| named(s, "sense.sock"))
            .and_then(Path::parent)
            .and_then(state)
    })
}

/// The bundle a `state_dir` belongs to, when it is a bundle's `state` directory.
pub fn bundle_of(state_dir: &Path) -> Option<PathBuf> {
    state_dir
        .file_name()
        .is_some_and(|n| n == "state")
        .then(|| state_dir.parent().map(Path::to_path_buf))
        .flatten()
}

/// `<bundle>/a2a/public-identity.json`.
fn own_did_file(state_dir: &Path) -> Option<PathBuf> {
    Some(
        bundle_of(state_dir)?
            .join("a2a")
            .join("public-identity.json"),
    )
}

/// The DID this agent's bundle already publishes, if any.
pub fn published_own_did(state_dir: &Path) -> Option<String> {
    own_did_in(state_dir, "did")
}

/// The DID whose key this agent lost and replaced, until its peers can be led from it.
pub fn lost_own_did(state_dir: &Path) -> Option<String> {
    own_did_in(state_dir, LOST_DID)
}

/// Beside `did` in the published file, so a bundle taken to another machine still says it.
const LOST_DID: &str = "lostDid";

fn own_did_in(state_dir: &Path, field: &str) -> Option<String> {
    let text = std::fs::read_to_string(own_did_file(state_dir)?).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let did = value.get(field)?.as_str()?;
    did.starts_with("did:key:").then(|| did.to_owned())
}

/// Publishes this agent's own DID at `<bundle>/a2a/public-identity.json`, the bundle one level
/// above `state`. A buddy holding this agent's vault escrow reads it over ssh on this host: only
/// the agent writes its own bundle, so the DID is never taken from a message or the card port.
/// Returns whether the file changed. A DID is public, so the file holds no secret.
pub fn publish_own_did(state_dir: &Path, did: &str) -> std::io::Result<bool> {
    publish_own_dids(state_dir, did, lost_own_did(state_dir).as_deref())
}

/// [`publish_own_did`], with the DID whose key was lost, if peers still have to be led from one.
pub fn publish_own_dids(state_dir: &Path, did: &str, lost: Option<&str>) -> std::io::Result<bool> {
    let Some(file) = own_did_file(state_dir) else {
        return Ok(false);
    };
    if published_own_did(state_dir).as_deref() == Some(did)
        && lost_own_did(state_dir).as_deref() == lost
    {
        return Ok(false);
    }
    let mut dids = serde_json::json!({ "did": did });
    if let Some(lost) = lost {
        dids[LOST_DID] = lost.into();
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension("json.tmp");
    std::fs::write(&tmp, format!("{dids}\n"))?;
    std::fs::rename(&tmp, &file)?;
    Ok(true)
}

/// The peers file to load: `--peers-file` when given (it must exist), else `peers.json` under
/// `--state-dir` or the bundle state directory, when that file exists. `None` means no peers.
pub fn resolve_peers_file(
    explicit: Option<&Path>,
    state_dir: Option<&Path>,
    token_file: Option<&Path>,
    socket: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    state_dir
        .map(Path::to_path_buf)
        .or_else(|| bundle_state_dir(token_file, socket))
        .map(|dir| peers_file_in(&dir))
        .filter(|path| path.is_file())
}
