use crate::config::SenseBinding;
use crate::friends::FriendDirectory;
use ouro_core::exec::{Trust, effective_trust};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundSender {
    pub transport: String,
    pub external_id: String,
    /// `None` for a sender no friend record claims; they are a stranger.
    pub friend_id: Option<String>,
    pub display_name: Option<String>,
    pub friend_trust: Trust,
    pub ceiling: Trust,
    pub effective: Trust,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BindError {
    #[error("sense `{sense_id}` is not bound to transport `{transport}`")]
    TransportNotBound { sense_id: String, transport: String },
}

/// Binds an inbound sender: the transport must be one the host bound to this plugin, identity
/// comes only from the directory, and the ceiling comes only from host config.
pub fn bind(
    binding: &SenseBinding,
    directory: &dyn FriendDirectory,
    transport: &str,
    external_id: &str,
) -> Result<BoundSender, BindError> {
    bind_in_tenant(binding, directory, transport, external_id, None)
}

/// [`bind`] with the tenant the plugin reported. It can only narrow a match, never widen one.
pub fn bind_in_tenant(
    binding: &SenseBinding,
    directory: &dyn FriendDirectory,
    transport: &str,
    external_id: &str,
    tenant: Option<&str>,
) -> Result<BoundSender, BindError> {
    let ceiling = binding
        .ceiling_for(transport)
        .ok_or_else(|| BindError::TransportNotBound {
            sense_id: binding.sense_id.clone(),
            transport: transport.into(),
        })?;
    let friend = directory.lookup_in_tenant(transport, external_id, tenant);
    let friend_trust = friend.as_ref().map_or(Trust::Stranger, |f| f.trust_level);
    Ok(BoundSender {
        transport: transport.into(),
        external_id: external_id.into(),
        friend_id: friend.as_ref().map(|f| f.id.clone()),
        display_name: friend.map(|f| f.name),
        friend_trust,
        ceiling,
        effective: effective_trust(friend_trust, ceiling),
    })
}

/// The A2A sense trusts a sender above Friend only when it vouches that the signer's DID is in
/// its peers file (`transport_meta.peer`); any other A2A sender runs at Friend at most.
pub fn cap_unlisted_peer(
    sense_id: &str,
    sender: &mut BoundSender,
    transport_meta: &serde_json::Value,
) {
    if sense_id == "a2a" && transport_meta.get("peer") != Some(&true.into()) {
        sender.effective = sender.effective.min(Trust::Friend);
    }
}

/// A group conversation as its sense reported it in `transport_meta` (`is_group`, optional
/// `chat_name`, `participants` handles), each handle resolved through the friend directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GroupChat {
    pub name: Option<String>,
    pub participants: Vec<Participant>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Participant {
    pub handle: String,
    /// `(name, friend_id)` when a friend record claims the handle.
    pub friend: Option<(String, String)>,
}

impl Participant {
    /// `Ari (friend_id: ari)` for a known friend, else the raw handle.
    pub fn label(&self) -> String {
        match &self.friend {
            Some((name, id)) => format!("{name} (friend_id: {id})"),
            None => self.handle.clone(),
        }
    }
}

/// The group an inbound came from, including the native group kinds on Telegram and Teams.
pub fn group_chat(
    directory: &dyn FriendDirectory,
    transport: &str,
    tenant: Option<&str>,
    meta: &serde_json::Value,
) -> Option<GroupChat> {
    let native_group = match transport {
        "telegram" => matches!(meta["chat_type"].as_str(), Some("group" | "supergroup")),
        "teams" => matches!(
            meta["conversation_type"].as_str(),
            Some("groupChat" | "channel")
        ),
        _ => false,
    };
    if !meta["is_group"].as_bool().unwrap_or(native_group) {
        return None;
    }
    let mut participants: Vec<Participant> = Vec::new();
    let handles = meta
        .get("participants")
        .and_then(serde_json::Value::as_array);
    for handle in handles.into_iter().flatten().filter_map(text) {
        if participants.iter().all(|p| p.handle != handle) {
            let friend = directory.lookup_in_tenant(transport, handle, tenant);
            participants.push(Participant {
                handle: handle.into(),
                friend: friend.map(|f| (f.name, f.id)),
            });
        }
    }
    Some(GroupChat {
        name: meta.get("chat_name").and_then(text).map(str::to_string),
        participants,
    })
}

fn text(v: &serde_json::Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}
