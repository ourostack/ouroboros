use ouro_core::friend_files::{read_friend, read_friends};
use serde_json::{Value, json};

const MERGED: &str = include_str!("fixtures/merged-friend.jsonl");

fn copies() -> [Value; 2] {
    let rows: Vec<Value> = MERGED
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    rows.try_into().unwrap()
}

fn read(rows: &[Value]) -> Result<Value, String> {
    let lines: Vec<String> = rows.iter().map(Value::to_string).collect();
    read_friend(&lines.join("\n"), "pat")
}

/// The example `@ouro.bot/friends` keeps for its readers, in every order and line ending.
#[test]
fn both_copies_changes_are_kept_and_what_either_took_away_stays_away() {
    let pat = read_friend(MERGED, "pat").unwrap();
    for (key, value) in [
        ("name", json!("Pat")),
        ("role", json!("stranger")),
        ("trustLevel", json!("stranger")),
        ("admissionState", json!("revoked")),
        ("externalIds", json!([])),
        ("updatedAt", json!("2026-12-20T16:02:00.000Z")),
    ] {
        assert_eq!(pat[key], value, "{key}");
    }
    let notes: Vec<_> = pat["notes"].as_object().unwrap().iter().collect();
    let said: Vec<_> = notes
        .iter()
        .map(|(k, v)| (k.as_str(), &v["value"]))
        .collect();
    assert_eq!(said, [("drink", &json!("tea")), ("game", &json!("chess"))]);

    let [a, b] = copies();
    assert_eq!(read(&[b.clone(), a.clone()]).unwrap(), pat);
    assert_eq!(read(&[a, b.clone(), b]).unwrap(), pat);
    assert_eq!(
        read_friend(&MERGED.replace('\n', "\r\n"), "PAT").unwrap(),
        pat
    );
}

/// Whoever saw the other's change and changed it again decides, up or down.
#[test]
fn a_change_made_knowing_the_other_wins() {
    let [a, mut b] = copies();
    let access = "61dd43ff8a7bc08e77a48c88c8d4b6a2";
    b["_sync"]["copies"]["a"] = a["_sync"]["copies"]["a"].clone();
    b["_sync"]["versions"][access]["a"] = json!(1);
    b["recordGeneration"] = json!(2);
    let pat = read(&[a, b]).unwrap();
    assert_eq!(pat["trustLevel"], "family");
    assert_eq!(pat["admissionState"], "active");
}

/// One copy learned it's an agent before anyone knew the agent's key: that's no disagreement.
#[test]
fn a_person_the_other_copy_calls_an_agent_without_a_key_is_still_joined() {
    let [mut a, b] = copies();
    a["kind"] = json!("agent");
    a["agentMeta"] = json!({"bundleName": "pat"});
    assert_eq!(read(&[a, b]).unwrap()["name"], "Pat");
}

/// A followed key change stays followed whichever copy has it. Two answers for one old key are
/// never settled by which line comes first.
#[test]
fn key_changes_are_kept_unless_the_copies_disagree() {
    let both_orders = |older: Value, newer: Value| {
        let [mut a, mut b] = copies();
        a["retiredDids"] = older;
        b["retiredDids"] = newer;
        let read = |rows: &[Value]| read(rows).map(|pat| pat["retiredDids"].clone());
        let one_way = read(&[a.clone(), b.clone()]);
        assert_eq!(read(&[b, a]), one_way);
        one_way
    };
    let kept = json!({"did:key:old": "did:key:new"});
    assert_eq!(both_orders(kept.clone(), Value::Null), Ok(kept.clone()));
    assert_eq!(both_orders(kept.clone(), kept.clone()), Ok(kept.clone()));
    assert_eq!(
        both_orders(kept.clone(), json!({"did:key:older": "did:key:old"})),
        Ok(json!({"did:key:old": "did:key:new", "did:key:older": "did:key:old"}))
    );
    let other = json!({"did:key:old": "did:key:other"});
    assert!(both_orders(kept, other).is_err());
}

#[test]
fn different_notes_under_one_key_are_both_kept() {
    let [mut a, mut b] = copies();
    a["notes"] = json!({"drink": {"value": "tea"}});
    b["notes"] = json!({"drink": {"value": "coffee"}});
    let drink = "d73325b51f3c4bbe0279511d538381ae";
    b["_sync"]["versions"][drink] = json!({"b": 1});
    let pat = read(&[a, b]).unwrap();
    let notes = pat["notes"].as_object().unwrap();
    let mut said: Vec<_> = notes
        .values()
        .map(|n| n["value"].as_str().unwrap())
        .collect();
    said.sort_unstable();
    assert_eq!(said, ["coffee", "tea"]);
    assert!(notes.contains_key("drink"));
}

#[test]
fn what_cannot_be_joined_safely_is_nobody() {
    let with = |change: &dyn Fn(&mut Value, &mut Value)| {
        let [mut a, mut b] = copies();
        change(&mut a, &mut b);
        read(&[a, b])
    };
    let refused: [(&str, Result<Value, String>); 9] = [
        (
            "another person",
            with(&|_, b| b["recordIncarnation"] = json!("other")),
        ),
        (
            "another file's",
            with(&|a, b| (a["id"], b["id"]) = (json!("sam"), json!("sam"))),
        ),
        ("a newer format", with(&|_, b| b["_sync"]["v"] = json!(2))),
        (
            "a trust nobody knows",
            with(&|_, b| b["trustLevel"] = json!("own")),
        ),
        (
            "a miscounted history",
            with(&|_, b| b["recordGeneration"] = json!(7)),
        ),
        (
            "one change, two records",
            with(&|a, b| {
                *b = a.clone();
                b["trustLevel"] = json!("family");
            }),
        ),
        (
            "two keys for one agent",
            with(&|a, b| {
                for (row, did) in [(a, "did:key:a"), (b, "did:key:b")] {
                    row["kind"] = json!("agent");
                    row["agentMeta"] = json!({"bundleName": "pat", "a2a": {"did": did}});
                }
            }),
        ),
        (
            "no history",
            with(&|_, b| {
                b.as_object_mut().unwrap().remove("_sync");
            }),
        ),
        (
            "a conflict",
            read_friend(&format!("<<<<<<< a\n{MERGED}>>>>>>> b\n"), "pat"),
        ),
    ];
    for (what, record) in refused {
        assert!(record.is_err(), "{what}: {record:?}");
    }
}

/// Git can also leave one whole-looking record with both copies' answers in it.
#[test]
fn a_record_that_answers_twice_is_nobody_and_any_other_single_one_reads_as_written() {
    let twice = r#"{"id":"pat","name":"Pat","trustLevel":"stranger","trustLevel":"family"}"#;
    assert!(
        read_friend(twice, "pat")
            .unwrap_err()
            .contains("trustLevel")
    );
    let deep = r#"{"id":"pat","notes":{"drink":{"value":"tea","value":"gin"}}}"#;
    assert!(read_friend(deep, "pat").is_err());

    let dir = tempfile::tempdir().unwrap();
    let old = json!({"id": "f1", "name": "Ari", "trust": "family", "n": [1, -2, 0.5, null, true]});
    std::fs::write(dir.path().join("ari.json"), format!("{old:#}\n")).unwrap();
    std::fs::write(dir.path().join("notes.txt"), "{}").unwrap();
    std::fs::create_dir(dir.path().join("folder.json")).unwrap();
    let read = read_friends(dir.path());
    assert_eq!(read, [(dir.path().join("ari.json"), Ok(old))]);
}
