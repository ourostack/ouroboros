use crate::config::SenseBinding;
use crate::friends::FriendDirectory;
use ouro_core::exec::{Trust, effective_trust};
use ouro_sense_sdk::{AskedBy, InboundParams};
use serde_json::{Value, json};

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
    /// Whose ask another agent says its message passes on; `effective` is no more than their trust.
    pub asked_by: Option<AskedBy>,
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
        asked_by: None,
    })
}

/// Binds whoever sent `p`, for a turn. Every channel is open unless its sense says otherwise: a
/// sender no friend record raises above stranger stays one, and the host runs no turn for them.
/// They are an acquaintance instead, never more, when they were already let in:
///
/// - the sense says so of this message, with `transport_meta.admitted` (mail screened in, a call
///   the agent placed, a program on this machine) or `peer` (a DID in the A2A peers file);
/// - they call from a number a known friend has. Caller ID can be faked, so the call is answered
///   but not bound to that friend;
/// - `vouched`, asked only of someone who would otherwise stay a stranger, says so.
///
/// A friend record that was revoked is never raised.
pub fn bind_inbound(
    binding: &SenseBinding,
    directory: &dyn FriendDirectory,
    p: &InboundParams,
    vouched: impl FnOnce() -> bool,
) -> Result<BoundSender, BindError> {
    let (from, tenant) = (p.sender_external_id.as_str(), crate::host::tenant_of(p));
    let mut sender = bind_in_tenant(binding, directory, &p.transport, from, tenant)?;
    let known = |f: crate::friends::FriendRecord| f.trust_level > Trust::Stranger && !f.revoked();
    let says = |key: &str| p.transport_meta.get(key) == Some(&true.into());
    if sender.friend_trust == Trust::Stranger
        && !directory
            .lookup_in_tenant(&p.transport, from, tenant)
            .is_some_and(|f| f.revoked())
        && (says("admitted")
            || says("peer")
            || (p.transport == "voice_pstn"
                && ["voice", "imessage"]
                    .iter()
                    .any(|t| directory.lookup(t, from).is_some_and(known)))
            || vouched())
    {
        sender.friend_trust = Trust::Acquaintance;
        sender.effective = effective_trust(sender.friend_trust, sender.ceiling);
    }
    cap_unlisted_peer(&binding.sense_id, &mut sender, &p.transport_meta);
    sender.asked_by = asked_by(p);
    if let Some(asked) = &sender.asked_by {
        sender.effective = effective_trust(sender.effective, trust_of(asked));
    }
    Ok(sender)
}

/// Who [`bind_inbound`] gives a turn to on this sense, in words for the agent. `vouches` when the
/// connected sense answers `person.vouch`. A change to that rule changes these words too.
pub fn let_in(sense_id: &str, vouches: bool) -> String {
    if sense_id == "events" {
        return "nobody: it takes no messages. An outside event starts a turn only when it matches a watch the agent set".into();
    }
    if sense_id == "mail" {
        return "only addresses that were let in (`mail_sender` does that), as an acquaintance at most when the agent has no friend record for them. Mail from any other address waits, a friend's included. A sender's address can be faked".into();
    }
    let known = "people the agent has a friend record for, at acquaintance or above";
    let also = match sense_id {
        "voice" => {
            "and, as an acquaintance at most, whoever answers a call the agent placed or calls from a known friend's number. Caller ID can be faked"
        }
        "a2a" => {
            "those not in its peers file as a friend at most; and, as an acquaintance at most, agents in its peers file"
        }
        "ahp" => "and, as an acquaintance at most, a program that has this sense's access token",
        "imessage" | "telegram" | "cli" | "mcp" => "",
        _ if vouches => {
            "and, as an acquaintance at most, people this sense says belong, such as colleagues"
        }
        "teams" => "",
        _ => "and, as an acquaintance at most, whoever this sense says it let in",
    };
    if also.is_empty() {
        return format!("only {known}");
    }
    format!("{known}, {also}")
}

/// Whose ask another agent says `p` passes on.
pub fn asked_by(p: &InboundParams) -> Option<AskedBy> {
    (p.transport == "a2a")
        .then(|| AskedBy::read(&p.transport_meta["asked_by"]))
        .flatten()
}

/// How far the agent that passed on an ask trusts who asked.
pub fn trust_of(asked: &AskedBy) -> Trust {
    let trust = asked.trust.as_deref().map(str::to_ascii_lowercase);
    trust
        .and_then(|t| Trust::parse(&t))
        .unwrap_or(Trust::Friend)
}

/// What tells the people one agent passes on asks for apart, on one line: how far they are
/// trusted, and the agent's reference for them, else their name and chat. The journal's
/// `OWED_SQL` groups by the same.
pub fn asker_key(asked: &AskedBy) -> String {
    let trust = trust_of(asked);
    match &asked.who {
        Some(who) => json!([trust.as_str(), who]),
        None => json!([trust.as_str(), asked.name, asked.chat]),
    }
    .to_string()
}

/// Whether `a` and `b`, from one sender, pass on the same person's ask, or neither does. One turn
/// runs at one trust and passes on one name, so messages that differ in this never share one.
pub(crate) fn same_asker(a: &InboundParams, b: &InboundParams) -> bool {
    let who = |p| asked_by(p).map(|asked| asker_key(&asked));
    who(a) == who(b)
}

/// Whether what the agent sent `p`'s chat, saved with `sent_for` as its `asked_by`, was for the
/// person whose ask `p` passes on, or both were the sender's own.
pub(crate) fn sent_for_asker(p: &InboundParams, sent_for: &Value) -> bool {
    let who = |asked: Option<AskedBy>| asked.map(|asked| asker_key(&asked));
    p.transport != "a2a" || who(asked_by(p)) == who(AskedBy::read(sent_for))
}

/// Writes whose ask `p` passes on in one form before it is journaled, so everything that reads it
/// there agrees on who it was. A trust that names no level is left out. Somebody it gives neither
/// a reference nor a name is known by the message, however often that one is read: two people it
/// says nothing of are never taken for one.
pub(crate) fn settle_asker(p: &mut InboundParams) {
    let asked = asked_by(p).map(|asked| AskedBy {
        trust: (asked.trust.as_deref())
            .and_then(|t| Trust::parse(&t.to_ascii_lowercase()))
            .map(|t| t.as_str().into()),
        ..asked.known_by(&p.idempotency_key)
    });
    if let Some(meta) = p.transport_meta.as_object_mut()
        && meta.contains_key("asked_by")
        && p.transport == "a2a"
    {
        meta.insert("asked_by".into(), json!(asked));
    }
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

/// Where a sense that doesn't send `is_group` puts the chat's kind in `transport_meta`, and which
/// kinds are groups.
pub(crate) fn native_group_kinds(transport: &str) -> Option<(&'static str, [&'static str; 2])> {
    match transport {
        "telegram" => Some(("chat_type", ["group", "supergroup"])),
        "teams" => Some(("conversation_type", ["groupChat", "channel"])),
        _ => None,
    }
}

/// Whether `transport_meta` says the chat is a group.
pub(crate) fn is_group(transport: &str, meta: &serde_json::Value) -> bool {
    meta["is_group"].as_bool().unwrap_or_else(|| {
        native_group_kinds(transport)
            .is_some_and(|(key, kinds)| meta[key].as_str().is_some_and(|k| kinds.contains(&k)))
    })
}

/// The group an inbound came from, including the native group kinds on Telegram and Teams.
pub fn group_chat(
    directory: &dyn FriendDirectory,
    transport: &str,
    tenant: Option<&str>,
    meta: &serde_json::Value,
) -> Option<GroupChat> {
    if !is_group(transport, meta) {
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
