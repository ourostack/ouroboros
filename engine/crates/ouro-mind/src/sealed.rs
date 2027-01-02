//! `sealed` in `agent.json`: the places nothing leaves, each a name with the chats that are in it.
//!
//! ```json
//! "sealed": { "acme": ["tenant:<id>", "teams:<chat>"], "book club": ["imessage:<chat>"] }
//! ```
//!
//! An entry is a chat as sessions name it (`<sense>:<conversation>`), every chat of a tenant
//! (`tenant:<id>`) or every chat of a sense (`<sense>:`). A sense nobody knows could be a slip that
//! would seal nothing, so it counts as a setting that can't be read. So does one phone number or
//! call: each call has a name of its own, so only a whole sense seals calls.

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

/// What begins the names of chats, beside the senses `agent.json` sets up.
const SENSES: [&str; 12] = [
    "a2a",
    "acp",
    "ahp",
    "cli",
    "imessage",
    "mail",
    "mcp",
    "pstn",
    "teams",
    "telegram",
    "voice",
    "voice_pstn",
];

/// Those of [`SENSES`] whose chats are phone calls.
const CALLS: [&str; 3] = ["pstn", "voice", "voice_pstn"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Chat(String),
    Tenant(String),
    Sense(String),
}

impl Entry {
    fn read(entry: &Value, senses: &Value) -> Option<Self> {
        let (kind, rest) = entry.as_str()?.trim().split_once(':')?;
        let (kind, rest) = (kind.trim(), rest.trim());
        if kind.eq_ignore_ascii_case("tenant") {
            return (!rest.is_empty()).then(|| Self::Tenant(rest.to_lowercase()));
        }
        let sense = named(kind, senses)?;
        let is_calls = |name: &str| CALLS.iter().any(|calls| name.eq_ignore_ascii_case(calls));
        let transport = senses[&sense]["transport"].as_str().unwrap_or(&sense);
        let calls = is_calls(&sense) || is_calls(transport);
        let set_up = set_up(senses).any(|name| name == sense);
        Some(match rest {
            // Whatever the owner calls them, calls are named by what `voice` is set to.
            "" if calls && !set_up => Self::Sense("voice".into()),
            "" => Self::Sense(sense),
            _ if calls => return None,
            chat => Self::Chat(format!("{sense}:{chat}")),
        })
    }
}

/// The sense `name` means, as `senses` in `agent.json` or this engine spells it.
fn named(name: &str, senses: &Value) -> Option<String> {
    let mut known = SENSES.into_iter().chain(set_up(senses));
    Some(known.find(|sense| sense.eq_ignore_ascii_case(name))?.into())
}

/// Each sense `agent.json` sets up, and the name its chats begin with where it gives one.
fn set_up(senses: &Value) -> impl Iterator<Item = &str> {
    let senses = senses.as_object().into_iter().flatten();
    let names = senses.flat_map(|(id, sense)| [Some(id.as_str()), sense["transport"].as_str()]);
    names.flatten()
}

impl Sealed {
    /// What `sealed` in `agent`, all of `agent.json`, seals.
    pub fn of(agent: &Value) -> Self {
        let places = match &agent["sealed"] {
            Value::Null => return Self::Nothing,
            Value::Object(places) => places,
            _ => return Self::Unreadable,
        };
        let read = places.iter().map(|(name, chats)| {
            let chats: Option<Vec<_>> = (chats.as_array()?.iter())
                .map(|entry| Entry::read(entry, &agent["senses"]))
                .collect();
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
            (json!({"acme": ["taems:a"]}), Sealed::Unreadable),
            (json!({"acme": ["voice:+15550100"]}), Sealed::Unreadable),
            (json!({"acme": ["phone:+15550100"]}), Sealed::Unreadable),
            (
                json!({"acme": ["voice:", "pstn:", "Voice_PSTN:", "phone:"]}),
                Sealed::Places(BTreeMap::from([(
                    "acme".into(),
                    ["voice", "voice", "voice_pstn", "phone"]
                        .map(|sense| Entry::Sense(sense.into()))
                        .into(),
                )])),
            ),
            (
                json!({"acme": ["teams:19:a@thread", "Tenant:AB-1", "Slack:"]}),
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
            let agent = json!({"senses": {"slack": {}, "phone": {"transport": "voice_pstn"}}, "sealed": sealed});
            assert_eq!(Sealed::of(&agent), read, "{sealed}");
        }
    }
}
