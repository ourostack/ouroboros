#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Real-world phone content: every file in `tests/corpus/` is a BlueBubbles webhook shaped like
//! what an iPhone really sends (videos, Live Photos, voice messages, edits, unsends, group
//! changes, emoji-only text), with what it must become. A new shape someone meets in the wild is
//! one file here, never new test code.
//!
//! A case's `expect` says `outcome` (`inbound` or `ignored`, never an error) and, for an inbound
//! one, any of: `sender`, `text`, `reaction`, `target`, `reply_to`, `is_group`, `edited`, `idempotency_key`, and
//! `attachments` as `[mime, name]` pairs in order.

use ouro_sense_sdk::{ContentBlock, InboundParams};
use sense_imessage::event::{ParsedEvent, parse_webhook_event};
use serde_json::{Value, json};
use std::path::Path;

fn check(case: &Value) -> Result<(), String> {
    let expect = &case["expect"];
    let parsed =
        parse_webhook_event(&case["webhook"], 1_000).map_err(|e| format!("refused: {e}"))?;
    let params: InboundParams = match (parsed, expect["outcome"].as_str()) {
        (ParsedEvent::Ignored(_), Some("ignored")) => return Ok(()),
        (ParsedEvent::Ignored(why), _) => return Err(format!("ignored ({why}), expected a turn")),
        (ParsedEvent::Inbound { .. }, Some("ignored")) => {
            return Err("a turn, expected none".into());
        }
        (ParsedEvent::Inbound { params, .. }, _) => *params,
    };
    let mut got = json!({});
    let text: Vec<&str> = params
        .content_blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    got["sender"] = json!(params.sender_external_id);
    got["text"] = json!(text.join("\n"));
    got["reaction"] = params.transport_meta["reaction"]["emoji"]
        .as_str()
        .or_else(|| params.transport_meta["reaction"]["name"].as_str())
        .map_or(Value::Null, |r| json!(r));
    got["target"] = params
        .content_blocks
        .iter()
        .find_map(|b| match b {
            ContentBlock::Reaction {
                target_external_id, ..
            } => Some(json!(target_external_id)),
            _ => None,
        })
        .unwrap_or(Value::Null);
    got["reply_to"] = params.transport_meta["reply_to"]["message_id"].clone();
    got["is_group"] = params.transport_meta["is_group"].clone();
    got["edited"] = json!(params.transport_meta["edited"].as_bool().unwrap_or(false));
    got["idempotency_key"] = json!(params.idempotency_key);
    got["attachments"] = params
        .attachments
        .iter()
        .map(|a| json!([a.mime, a.name]))
        .collect();
    for (field, want) in expect.as_object().unwrap() {
        if field != "outcome" && got[field] != *want {
            return Err(format!("{field}: got {}, expected {want}", got[field]));
        }
    }
    Ok(())
}

#[test]
fn every_corpus_case_becomes_what_it_should() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
    let mut failures = Vec::new();
    let mut count = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        count += 1;
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        let case: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap())
            .unwrap_or_else(|e| panic!("{name}: not JSON: {e}"));
        if let Err(e) = check(&case) {
            failures.push(format!(
                "{name}: {e}\n    ({})",
                case["note"].as_str().unwrap_or("")
            ));
        }
    }
    assert!(count > 0, "no corpus cases in {}", dir.display());
    failures.sort();
    assert!(
        failures.is_empty(),
        "{} of {count} corpus cases failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
