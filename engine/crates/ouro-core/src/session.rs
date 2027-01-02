//! The chat and thread named by a session or a `send_message` address.

/// Transports where a reply in a thread stays in the chat's one session.
pub const UNIFIED_THREAD_TRANSPORTS: &[&str] = &["imessage"];

/// A thread can itself contain `#`, and a mail address can contain it before the `@`.
pub fn split_thread<'a>(transport: &str, chat: &'a str) -> (&'a str, Option<&'a str>) {
    if UNIFIED_THREAD_TRANSPORTS.contains(&transport) {
        return (chat, None);
    }
    let start = if transport == "mail" {
        chat.find('@').unwrap_or(0)
    } else {
        0
    };
    match chat[start..].find('#') {
        Some(i) => (&chat[..start + i], Some(&chat[start + i + 1..])),
        None => (chat, None),
    }
}

/// The chat part of a qualified session, preserving the thread's exact spelling.
pub fn session_chat<'a>(sense: &str, id: &'a str) -> Option<&'a str> {
    let chat = id
        .trim_start()
        .strip_prefix(sense)?
        .strip_prefix(':')?
        .trim_start();
    let chat = if split_thread(sense, chat).1.is_some() {
        chat
    } else {
        chat.trim_end()
    };
    (!chat.is_empty()).then_some(chat)
}

/// Only a session name gives `#` a meaning. A native chat id is opaque.
pub fn send_target<'a>(sense: &str, id: &'a str) -> (&'a str, Option<&'a str>) {
    send_target_on(sense, sense, id)
}

/// The board names the transport, which need not have the name of its sense.
pub fn send_target_on<'a>(sense: &str, transport: &str, id: &'a str) -> (&'a str, Option<&'a str>) {
    let (chat, thread) = session_chat(sense, id)
        .or_else(|| session_chat(transport, id))
        .map_or((id.trim_start(), None), |chat| {
            split_thread(transport, chat)
        });
    (chat.trim_end(), thread)
}

/// The thread this send answered. A fallback keeps the actual main-chat session
/// on the receipt, so only the original call can supply the requested thread.
pub fn answered_thread(input: &serde_json::Value, receipt: &serde_json::Value) -> Option<String> {
    if receipt["delivered"] != true {
        return None;
    }
    addressed_thread(input, receipt)
}

/// The thread a validated delivery or A2A submission was addressed to.
pub fn addressed_thread(input: &serde_json::Value, receipt: &serde_json::Value) -> Option<String> {
    let session = receipt["session"].as_str()?;
    if receipt["thread_id"].is_string() {
        return Some(session.into());
    }
    if !receipt["thread_fallback"].is_string() {
        return None;
    }
    let sense = input["sense"].as_str()?.trim();
    let (transport, _) = session.split_once(':')?;
    let (_, thread) = send_target_on(sense, transport, input["conversation_id"].as_str()?);
    Some(format!("{session}#{}", thread?))
}
