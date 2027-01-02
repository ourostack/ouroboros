//! The JSON records `ouro` and ouro-v2 keep in a vault item's password, as far as they can be
//! described without their values.

use ouro_vault::Contents;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::ops::{Deref, DerefMut};
use zeroize::Zeroize;

/// A record with secrets in it, whose texts are wiped once it is done with.
pub(super) struct Wiped(pub Value);

impl Deref for Wiped {
    type Target = Value;
    fn deref(&self) -> &Value {
        &self.0
    }
}

impl DerefMut for Wiped {
    fn deref_mut(&mut self) -> &mut Value {
        &mut self.0
    }
}

impl Drop for Wiped {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

fn wipe(value: &mut Value) {
    match value {
        Value::String(text) => text.zeroize(),
        Value::Array(items) => items.iter_mut().for_each(wipe),
        Value::Object(fields) => fields.values_mut().for_each(wipe),
        _ => {}
    }
}

/// A runtime settings item, which senses and integrations on v1 read.
pub(super) enum Record {
    Kept {
        fields: Vec<String>,
        revision: String,
    },
    Missing,
    Invalid(String),
}

/// `names` in the order `ouro` lists them.
pub(super) fn sort(names: &mut [String]) {
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
}

fn keys(value: &Value) -> Vec<String> {
    let fields = value.as_object().into_iter().flatten();
    let mut keys: Vec<String> = fields.map(|(key, _)| key.clone()).collect();
    sort(&mut keys);
    keys
}

pub(super) fn runtime_config(contents: &Contents, item: &str) -> Record {
    let found = match contents.find(item) {
        Ok(Some(found)) => found,
        Ok(None) => return Record::Missing,
        Err(e) => return Record::Invalid(e.to_string()),
    };
    let text = found.password.as_ref().map_or("", |text| text);
    let record = match runtime_record(text, item) {
        Ok(record) => record,
        Err(why) => return Record::Invalid(why),
    };
    let mut fields = Vec::new();
    paths("", &record["config"], &mut fields);
    sort(&mut fields);
    Record::Kept {
        fields,
        revision: revision(&record),
    }
}

/// The runtime settings record in `text`, what `item` holds, or why it isn't one.
pub(super) fn runtime_record(text: &str, item: &str) -> Result<Wiped, String> {
    let record = serde_json::from_str(text)
        .map(Wiped)
        .map_err(|_| format!("vault item {item} is not valid JSON"))?;
    let wrong = [
        (!record.is_object(), "must be an object"),
        (record["schemaVersion"] != 1, "schemaVersion must be 1"),
        (
            record["kind"] != "runtime-config",
            "kind must be runtime-config",
        ),
        (
            record["updatedAt"]
                .as_str()
                .is_none_or(|at| at.trim().is_empty()),
            "updatedAt must be non-empty",
        ),
        (!record["config"].is_object(), "config must be an object"),
    ];
    match wrong.iter().find(|(wrong, _)| *wrong) {
        Some((_, why)) => Err(format!("runtime credential payload {why}")),
        None => Ok(record),
    }
}

/// The dotted path of every value in `value`, such as `bluebubbles.password`.
fn paths(at: &str, value: &Value, found: &mut Vec<String>) {
    let Some(fields) = value.as_object() else {
        if !at.is_empty() {
            found.push(at.into());
        }
        return;
    };
    for (key, child) in fields {
        let at = match at {
            "" => key.clone(),
            at => format!("{at}.{key}"),
        };
        paths(&at, child, found);
    }
}

/// What tells one saving of a record from another, as `ouro` works it out.
pub(super) fn revision(record: &Value) -> String {
    let mut hash = Sha256::new();
    hash_sorted(record, &mut hash);
    let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    format!("runtime_{}", &hex[..16])
}

/// Feeds `value` to `hash` as JSON with every object's keys in order, a piece at a time, so the
/// whole text with its secrets is never in one place.
fn hash_sorted(value: &Value, hash: &mut Sha256) {
    match value {
        Value::Array(items) => {
            hash.update("[");
            for (i, item) in items.iter().enumerate() {
                hash.update(if i == 0 { "" } else { "," });
                hash_sorted(item, hash);
            }
            hash.update("]");
        }
        Value::Object(fields) => {
            hash.update("{");
            for (i, key) in keys(value).iter().enumerate() {
                hash.update(if i == 0 { "" } else { "," });
                hash.update(Value::from(key.as_str()).to_string());
                hash.update(":");
                hash_sorted(&fields[key], hash);
            }
            hash.update("}");
        }
        plain => {
            let mut text = plain.to_string();
            hash.update(&text);
            text.zeroize();
        }
    }
}

type Fields = (Vec<String>, Vec<String>);

/// Each provider's saved credential: the names of its credential and config fields, or what is
/// wrong with it. Two of the same name are both given.
pub(super) fn providers(contents: &Contents) -> Vec<(String, Result<Fields, String>)> {
    let mut found: Vec<_> = contents
        .items
        .iter()
        .filter_map(|item| {
            let provider = item.name.strip_prefix("providers/")?;
            let text = item.password.as_ref().map_or("", |text| text);
            let held = serde_json::from_str(text)
                .map(Wiped)
                .ok()
                .filter(|record| {
                    record["kind"] == "provider-credential"
                        && record["schemaVersion"] == 1
                        && record["credentials"].is_object()
                        && record["config"].is_object()
                })
                .map(|record| (keys(&record["credentials"]), keys(&record["config"])))
                .ok_or_else(|| "not a provider credential ouro wrote".to_owned());
            Some((provider.to_owned(), held))
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The same record put through `runtimeConfigRevision` in src/heart/runtime-credentials.ts.
    #[test]
    fn a_revision_is_the_one_ouro_gives() {
        let record = json!({
            "updatedAt": "2027-01-02T03:04:05.006Z", "schemaVersion": 1, "kind": "runtime-config",
            "config": {"voice": {"b": [1, "two\n\u{fc}"], "a": null}, "on": true},
        });
        assert_eq!(revision(&record), "runtime_94ba9a7f62e10f66");
    }

    #[test]
    fn a_wiped_record_keeps_no_text() {
        let mut record = json!({"a": ["secret", {"b": "secret"}], "c": 1});
        wipe(&mut record);
        assert_eq!(record, json!({"a": ["", {"b": ""}], "c": 1}));
    }
}
