//! Edits to a bundle's `agent.json` that keep every byte they don't change.

use serde_json::{Deserializer, Value};
use std::ops::Range;
use std::path::Path;

/// Turns `sense` on in the `agent.json` of the bundle at `root`, with one text setting of its own
/// when there is one; whether that changed the file.
pub fn enable_sense(
    root: &Path,
    sense: &str,
    setting: Option<(&str, &str)>,
) -> Result<bool, String> {
    let path = root.join("agent.json");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("could not read {}: {e}", path.display()))?;
    let mut new = with_sense_on(&text, sense)?;
    if let Some((key, value)) = setting {
        new = with_setting(&new, sense, key, value);
    }
    // v1's name for iMessage. Both on would have doctor look for a sense ouro-v2 doesn't have.
    if sense == "imessage" {
        new = with_sense_off(&new, "bluebubbles");
    }
    if new == text {
        return Ok(false);
    }
    crate::models::write_atomically(&path, &new)?;
    Ok(true)
}

/// `text` (an `agent.json`) with `senses.<sense>.enabled` true and the sense's settings kept.
fn with_sense_on(text: &str, sense: &str) -> Result<String, String> {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let bom = &text[..text.len() - body.len()];
    let root: Value =
        serde_json::from_str(body).map_err(|e| format!("agent.json is not valid JSON: {e}"))?;
    if !root.is_object() {
        return Err("agent.json must hold a JSON object".into());
    }
    let on = r#"{"enabled": true}"#;
    let named = Value::String(sense.into()).to_string();
    let top = body.find('{').unwrap_or_default();
    let edited = match member(body, top, "senses") {
        None => insert(body, top, &format!(r#""senses": {{{named}: {on}}}"#)),
        Some(senses) if !body[senses.clone()].starts_with('{') => {
            replace(body, senses, &format!("{{{named}: {on}}}"))
        }
        Some(senses) => match member(body, senses.start, sense) {
            None => insert(body, senses.start, &format!("{named}: {on}")),
            Some(entry) if &body[entry.clone()] == "true" => body.to_string(),
            Some(entry) if !body[entry.clone()].starts_with('{') => replace(body, entry, on),
            Some(entry) => match member(body, entry.start, "enabled") {
                Some(enabled) => replace(body, enabled, "true"),
                None => insert(body, entry.start, r#""enabled": true"#),
            },
        },
    };
    Ok(format!("{bom}{edited}"))
}

/// `text`, a valid `agent.json`, with `sense` off if it was on, and its settings kept.
fn with_sense_off(text: &str, sense: &str) -> String {
    let top = text.find('{').unwrap_or_default();
    let entry = member(text, top, "senses")
        .filter(|all| text[all.clone()].starts_with('{'))
        .and_then(|all| member(text, all.start, sense));
    match entry {
        Some(entry) if &text[entry.clone()] == "true" => replace(text, entry, "false"),
        Some(entry) if text[entry.clone()].starts_with('{') => {
            match member(text, entry.start, "enabled") {
                Some(enabled) => replace(text, enabled, "false"),
                None => insert(text, entry.start, r#""enabled": false"#),
            }
        }
        _ => text.into(),
    }
}

/// `text`, an `agent.json` where `sense` is on, with that sense's setting `key` as `value`.
fn with_setting(text: &str, sense: &str, key: &str, value: &str) -> String {
    let value = Value::String(value.into()).to_string();
    let named = format!("{}: {value}", Value::String(key.into()));
    let top = text.find('{').unwrap_or_default();
    let entry = member(text, top, "senses").and_then(|all| member(text, all.start, sense));
    match entry {
        None => text.into(),
        Some(entry) if !text[entry.clone()].starts_with('{') => {
            replace(text, entry, &format!(r#"{{"enabled": true, {named}}}"#))
        }
        Some(entry) => match member(text, entry.start, key) {
            Some(old) => replace(text, old, &value),
            None => insert(text, entry.start, &named),
        },
    }
}

fn replace(text: &str, at: Range<usize>, with: &str) -> String {
    format!("{}{with}{}", &text[..at.start], &text[at.end..])
}

/// `text` with `new` as the first member of the object that starts at `object`, on a line of its
/// own when the member after it has one.
fn insert(text: &str, object: usize, new: &str) -> String {
    let (before, after) = text.split_at(object + 1);
    let rest = after.trim_start();
    if rest.starts_with('}') {
        return format!("{before}{new}{rest}");
    }
    let space = &after[..after.len() - rest.len()];
    let gap = if space.is_empty() { " " } else { space };
    format!("{before}{space}{new},{gap}{rest}")
}

/// Where the value of `key` lies in valid JSON `text`, in the object that starts at `object`. The
/// last one counts when the key is there twice, as it does for whoever parses it.
fn member(text: &str, object: usize, key: &str) -> Option<Range<usize>> {
    let skip = |at: usize| at + (text[at..].len() - text[at..].trim_start().len());
    let value = |at: usize| {
        let mut one = Deserializer::from_str(&text[at..]).into_iter::<Value>();
        let value = one.next()?.ok()?;
        Some((value, at + one.byte_offset()))
    };
    let mut found = None;
    let mut at = skip(object + 1);
    while text[at..].starts_with('"') {
        let (name, end) = value(at)?;
        let start = skip(skip(end) + 1);
        let (_, end) = value(start)?;
        if name == key {
            found = Some(start..end);
        }
        at = skip(end);
        if text[at..].starts_with(',') {
            at = skip(at + 1);
        }
    }
    found
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_sense_is_turned_on_and_every_other_byte_stays() {
        for (before, after) in [
            (r#"{}"#, r#"{"senses": {"telegram": {"enabled": true}}}"#),
            (
                "\u{feff}{\n  \"name\": \"a{da\",\n  \"n\": 1.50\n}\n",
                "\u{feff}{\n  \"senses\": {\"telegram\": {\"enabled\": true}},\n  \"name\": \"a{da\",\n  \"n\": 1.50\n}\n",
            ),
            (
                "{\"senses\": {\n    \"cli\": {\"enabled\": true}\n  }, \"z\": 1}",
                "{\"senses\": {\n    \"telegram\": {\"enabled\": true},\n    \"cli\": {\"enabled\": true}\n  }, \"z\": 1}",
            ),
            (
                r#"{"x":{"telegram":{"enabled":false}},"senses":{"telegram":{"a":[1,"}"],"enabled":false}}}"#,
                r#"{"x":{"telegram":{"enabled":false}},"senses":{"telegram":{"a":[1,"}"],"enabled":true}}}"#,
            ),
            (
                r#"{"senses":{"telegram":{"ceiling":"friend"}}}"#,
                r#"{"senses":{"telegram":{"enabled": true, "ceiling":"friend"}}}"#,
            ),
            (
                r#"{"senses":{"telegram":false}}"#,
                r#"{"senses":{"telegram":{"enabled": true}}}"#,
            ),
            (
                r#"{"senses":null}"#,
                r#"{"senses":{"telegram": {"enabled": true}}}"#,
            ),
            (
                r#"{"senses":{"telegram":true}}"#,
                r#"{"senses":{"telegram":true}}"#,
            ),
        ] {
            let edited = with_sense_on(before, "telegram").unwrap();
            assert_eq!(edited, after);
            assert_eq!(with_sense_on(&edited, "telegram").unwrap(), edited);
        }
        for (before, after) in [
            (
                "\u{feff}{\"senses\": {\"a2a\": true}}",
                "\u{feff}{\"senses\": {\"a2a\": {\"enabled\": true, \"listen\": \"[::1]:9\"}}}",
            ),
            (
                r#"{"senses":{"a2a":{"listen":1,"enabled":true}}}"#,
                r#"{"senses":{"a2a":{"listen":"[::1]:9","enabled":true}}}"#,
            ),
            (
                r#"{"senses":{"a2a":{"enabled":true}}}"#,
                r#"{"senses":{"a2a":{"listen": "[::1]:9", "enabled":true}}}"#,
            ),
        ] {
            assert_eq!(with_setting(before, "a2a", "listen", "[::1]:9"), after);
        }
        for (before, after) in [
            (r#"{"senses":{"old":true}}"#, r#"{"senses":{"old":false}}"#),
            (
                r#"{"senses":{"old":{"port":1,"enabled":true}}}"#,
                r#"{"senses":{"old":{"port":1,"enabled":false}}}"#,
            ),
            (
                r#"{"senses":{"old":{"port":1}}}"#,
                r#"{"senses":{"old":{"enabled": false, "port":1}}}"#,
            ),
            (r#"{"senses":{"old":false}}"#, r#"{"senses":{"old":false}}"#),
            (r#"{"senses":{"a2a":true}}"#, r#"{"senses":{"a2a":true}}"#),
            (r#"{"name":"ada"}"#, r#"{"name":"ada"}"#),
        ] {
            assert_eq!(with_sense_off(before, "old"), after);
        }
        assert!(with_sense_on("[]", "telegram").is_err());
        assert!(with_sense_on("{", "telegram").is_err());
    }
}
