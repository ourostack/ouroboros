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
