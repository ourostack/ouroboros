//! An iMessage chat with one person goes by two names, `any;-;<who>` and `iMessage;-;<who>`, and
//! Messages may write either. A group has one.

/// The other name of `chat`, if it has two.
pub fn other_name(chat: &str) -> Option<String> {
    match chat.split_once(";-;")? {
        ("any", who) => Some(format!("iMessage;-;{who}")),
        ("iMessage", who) => Some(format!("any;-;{who}")),
        _ => None,
    }
}

/// Whether `a` and `b` name one chat.
pub fn one_chat(a: &str, b: &str) -> bool {
    a == b || other_name(a).as_deref() == Some(b)
}
