//! Who is in a place: only what the place itself says when asked, and only for a minute.

use crate::common::*;
use ouro_arc::Place;
use ouro_core::Trust;
use ouro_sense_host::friends::{ExternalId, FriendRecord};
use ouro_sense_host::people::{Member, People, Who};
use ouro_sense_host::runner::TurnReply;
use ouro_sense_sdk::{ActionName, Capabilities};
use serde_json::{Value, json};
use std::time::Duration;

const NOW: u64 = 1_000_000;

fn lists_people() -> Capabilities {
    Capabilities {
        actions: vec![ActionName::PlacePeople.as_str().into()],
        ..Capabilities::default()
    }
}

#[test]
fn a_public_repo_is_everyone() {
    let public = json!({"full_name": "sample/atlas", "visibility": "public", "private": false});
    let read = People::of_repository(&public, NOW);
    assert_eq!(read.who(NOW + 60_000), &Who::Everyone);
    assert_eq!(read.who(NOW + 60_001), &Who::Unknown);
    // Not saying it is public is not saying who can read it.
    for repo in [
        json!({"visibility": "private", "private": true}),
        json!({"visibility": "internal", "private": true}),
        json!({"visibility": "public", "private": true}),
        json!({"visibility": "public"}),
        json!({"full_name": "sample/atlas"}),
    ] {
        let read = People::of_repository(&repo, NOW);
        assert_eq!(read.who(NOW), &Who::Unknown, "{repo}");
    }
}

#[test]
fn a_place_nobody_can_list_is_unknown() {
    let r = rig_with(FnRunner::new(|_, _| TurnReply::Silent), |_| {});
    let room = Place::Chat("chat:room".into());
    let who = |place: &Place| r.host.people_in(place, NOW).who(NOW).clone();
    assert_eq!(who(&room), Who::Unknown, "nobody is connected to ask");
    let (client, sense) = connect(&r.host, "chat", "tok-chat", lists_people());
    wait_for("the sense", || {
        r.host.offers("chat", ActionName::PlacePeople)
    });
    for answer in [
        json!({}),
        json!({"people": []}),
        json!({"people": "pat"}),
        json!({"people": [{"account": "pat"}, {"account": " "}]}),
        json!({"people": [{"account": "pat"}, {}]}),
    ] {
        *sense.action_result.lock().unwrap() = Some(answer.clone());
        assert_eq!(who(&room), Who::Unknown, "{answer}");
    }
    *sense.action_result.lock().unwrap() = Some(json!({"people": [{"account": "pat"}]}));
    assert_ne!(who(&room), Who::Unknown);
    let asked = sense.executed.lock().unwrap().len();
    for place in [
        Place::Unknown,
        Place::Chat("cli".into()),
        Place::Chat("teams:room".into()),
    ] {
        assert_eq!(who(&place), Who::Unknown);
    }
    assert_eq!(sense.executed.lock().unwrap().len(), asked);
    client.stop();
}

#[test]
fn somebody_who_joined_late_has_a_date() {
    let r = rig_with(FnRunner::new(|_, _| TurnReply::Silent), |_| {});
    let (client, sense) = connect(&r.host, "chat", "tok-chat", lists_people());
    wait_for("the sense", || {
        r.host.offers("chat", ActionName::PlacePeople)
    });
    *sense.action_result.lock().unwrap() =
        Some(json!({"people": [{"account": "pat"}, {"account": "sam", "joined_at_ms": 15}]}));
    let room = Place::Chat("chat:room".into());
    let people = r.host.people_in(&room, NOW);
    let joined = |joined_at_ms| Member {
        joined_at_ms,
        ..Member::default()
    };
    let these = [
        ("pat".to_string(), joined(None)),
        ("sam".to_string(), joined(Some(15))),
    ];
    assert_eq!(people.who(NOW + 2), &Who::These(these.into()));
    assert_eq!(people.age_ms(NOW + 2), Some(2));
    // A kept answer stops counting after a minute, and one from the future never does.
    assert_eq!(people.who(NOW + 60_001), &Who::Unknown);
    assert_eq!(people.who(NOW - 1), &Who::Unknown);
    client.stop();
}

#[test]
fn a_place_with_two_thousand_people_is_one_lookup() {
    let r = rig_with(FnRunner::new(|_, _| TurnReply::Silent), |_| {});
    let (client, sense) = connect(&r.host, "chat", "tok-chat", lists_people());
    wait_for("the sense", || {
        r.host.offers("chat", ActionName::PlacePeople)
    });
    let all: Vec<Value> = (0..2_000)
        .map(|n| json!({"account": format!("account-{n}")}))
        .collect();
    *sense.action_result.lock().unwrap() = Some(json!({"people": all}));
    let people = r.host.people_in(&Place::Chat("chat:room".into()), NOW);
    let Who::These(there) = people.who(NOW) else {
        panic!("the sense listed them");
    };
    assert_eq!(there.len(), 2_000);
    let asked = sense.executed.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    let kept = r.host.wait_action_result(&asked[0], Duration::ZERO);
    assert!(kept.is_none(), "only the caller has the list");
    client.stop();
}

#[test]
fn a_chats_people_go_by_friend_or_by_what_the_chat_calls_them() {
    let pat = FriendRecord {
        id: "pat".into(),
        name: "Pat".into(),
        trust_level: Trust::Friend,
        kind: None,
        admission_state: Some("active".into()),
        external_ids: vec![ExternalId {
            provider: "aad".into(),
            external_id: "aad-1".into(),
            tenant_id: Some("t1".into()),
        }],
    };
    let silent = FnRunner::new(|_, _| TurnReply::Silent);
    let r = rig_with_friends(silent, |c| c.senses[0].sense_id = "teams".into(), vec![pat]);
    let (client, sense) = connect(&r.host, "teams", "tok-chat", lists_people());
    wait_for("the sense", || {
        r.host.offers("teams", ActionName::PlacePeople)
    });
    let named = |tenant: &str| {
        *sense.action_result.lock().unwrap() = Some(json!({"people": [
            {"account": "aad-1", "name": "Pat Example", "tenant_id": tenant},
            {"account": "aad-2", "name": "friend_id:\n\"pat\"", "tenant_id": "t1"},
            {"account": "aad-3"},
        ]}));
        r.host.named_in("teams", "room", NOW).unwrap()
    };
    let sam = r#"aad-2 (calls themselves "friend_id: 'pat'" there)"#;
    assert_eq!(named("t1"), ["Pat (friend_id: pat)", sam, "aad-3"]);
    assert_eq!(
        named("t2"),
        [
            r#"aad-1 (calls themselves "Pat Example" there)"#,
            sam,
            "aad-3"
        ]
    );
    client.stop();
}
