//! `sealed` in `agent.json`: the places nothing leaves, each a name with the chats that are in it.
//!
//! ```json
//! "sealed": { "acme": ["tenant:<id>", "teams:<chat>"], "book club": ["imessage:<chat>"] }
//! ```
//!
//! An entry is a chat as sessions name it (`<sense>:<conversation>`), every chat of a tenant
//! (`tenant:<id>`) or every chat of a sense (`<sense>:`).

use serde_json::Value;
use std::collections::BTreeMap;

/// The chats, tenants and senses each sealed place has. One that can't be read seals every chat
/// by itself: what it says to hold back is unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Sealed {
    #[default]
    Nothing,
    Places(BTreeMap<String, Vec<Entry>>),
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Chat(String),
    Tenant(String),
    Sense(String),
}

impl Entry {
    fn read(entry: &Value) -> Option<Self> {
        let (kind, rest) = entry.as_str()?.trim().split_once(':')?;
        let (kind, rest) = (kind.trim(), rest.trim());
        Some(match (kind, rest) {
            ("", _) | ("tenant", "") => return None,
            ("tenant", id) => Self::Tenant(id.to_lowercase()),
            (sense, "") => Self::Sense(sense.to_owned()),
            (sense, chat) => Self::Chat(format!("{sense}:{chat}")),
        })
    }
}

impl Sealed {
    /// What `sealed`, as `agent.json` has it, seals.
    pub fn of(sealed: &Value) -> Self {
        let places = match sealed {
            Value::Null => return Self::Nothing,
            Value::Object(places) => places,
            _ => return Self::Unreadable,
        };
        let read = places.iter().map(|(name, chats)| {
            let chats: Option<Vec<_>> = chats.as_array()?.iter().map(Entry::read).collect();
            // A place without a chat seals nothing, and whoever wrote it meant to.
            Some((name.clone(), chats.filter(|chats| !chats.is_empty())?))
        });
        match read.collect::<Option<BTreeMap<_, _>>>() {
            None => Self::Unreadable,
            Some(places) if places.is_empty() => Self::Nothing,
            Some(places) => Self::Places(places),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_seal_that_cannot_be_read_never_counts_as_none() {
        for (sealed, read) in [
            (Value::Null, Sealed::Nothing),
            (json!({}), Sealed::Nothing),
            (json!(["teams:a"]), Sealed::Unreadable),
            (json!({"acme": "teams:a"}), Sealed::Unreadable),
            (json!({"acme": []}), Sealed::Unreadable),
            (json!({"acme": ["teams"]}), Sealed::Unreadable),
            (json!({"acme": ["tenant:"]}), Sealed::Unreadable),
            (json!({"acme": ["teams:a", 7]}), Sealed::Unreadable),
            (
                json!({"acme": ["teams:19:a@thread", "tenant:AB-1", "slack:"]}),
                Sealed::Places(BTreeMap::from([(
                    "acme".into(),
                    vec![
                        Entry::Chat("teams:19:a@thread".into()),
                        Entry::Tenant("ab-1".into()),
                        Entry::Sense("slack".into()),
                    ],
                )])),
            ),
        ] {
            assert_eq!(Sealed::of(&sealed), read, "{sealed}");
        }
    }
}
