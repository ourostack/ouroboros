//! Edits to a bundle's `agent.json` that keep every byte they don't change.

use serde_json::{Deserializer, Value};
use std::ops::Range;
use std::path::Path;

/// Turns `sense` on in the `agent.json` of the bundle at `root`; whether that changed the file.
pub fn enable_sense(root: &Path, sense: &str) -> Result<bool, String> {
    let path = root.join("agent.json");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("could not read {}: {e}", path.display()))?;
    let new = with_sense_on(&text, sense)?;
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
        assert!(with_sense_on("[]", "telegram").is_err());
        assert!(with_sense_on("{", "telegram").is_err());
    }
}
