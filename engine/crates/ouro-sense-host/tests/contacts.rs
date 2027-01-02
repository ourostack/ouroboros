//! People in iMessage chats known by their contact card ([`ouro_sense_host::contacts`]).

use crate::common::*;
use ouro_core::exec::{Clock, SystemClock, Trust};
use ouro_sense_host::config::TransportBinding;
use ouro_sense_host::contacts::{Card, Contacts, SavedContacts};
use ouro_sense_host::friends::{
    BundleFriends, FriendDirectory, FriendRecord, StaticFriends, reachable_address, same_address,
};
use ouro_sense_host::runner::TurnReply;
use ouro_sense_sdk::client::SenseClient;
use ouro_sense_sdk::{ActionName, Capabilities, ContentBlock, InboundParams};
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PHONE: &str = "+15550100001";
const EMAIL: &str = "kit@example.test";
const OTHER: &str = "+15550100002";

type Read = dyn Fn(&[String]) -> Result<Vec<Card>, String> + Send + Sync;

/// A family member's contacts, and what was saved to friend records.
struct Book {
    read: Box<Read>,
    asked: Mutex<Vec<Vec<String>>>,
    linked: Mutex<Vec<(String, String)>>,
    fail_link: Mutex<bool>,
}

impl Contacts for Book {
    fn cards(&self, addresses: &[String]) -> Result<Vec<Card>, String> {
        self.asked.lock().unwrap().push(addresses.to_vec());
        (self.read)(addresses)
    }

    fn link(&self, friend_id: &str, address: &str) -> Result<(), String> {
        let fail = *self.fail_link.lock().unwrap();
        let pair = (friend_id.to_string(), address.to_string());
        self.linked.lock().unwrap().push(pair);
        match fail {
            true => Err("synthetic link failure".into()),
            false => Ok(()),
        }
    }
}

fn card(name: &str, addresses: &[&str]) -> Card {
    Card {
        name: name.into(),
        whose: Some("Pat".into()),
        addresses: addresses.iter().map(|a| a.to_string()).collect(),
        shared: Vec::new(),
    }
}

/// A host whose turns answer with who sent the message and who is in the group.
fn rig_reading(
    friends: Vec<FriendRecord>,
    read: impl Fn(&[String]) -> Result<Vec<Card>, String> + Send + Sync + 'static,
    patience: Duration,
) -> (Rig, Arc<Book>) {
    let runner = FnRunner::new(|req, _| {
        let group = req.group.clone().unwrap_or_default().participants;
        let group: Vec<_> = group.iter().map(|p| p.label()).collect();
        let id = req.sender.friend_id.clone().unwrap_or_default();
        TurnReply::Text(format!(
            "{id} {:?}: {}",
            req.sender.effective,
            group.join(", ")
        ))
    });
    rig_running(runner, friends, read, patience)
}

fn rig_running(
    runner: Arc<FnRunner>,
    friends: Vec<FriendRecord>,
    read: impl Fn(&[String]) -> Result<Vec<Card>, String> + Send + Sync + 'static,
    patience: Duration,
) -> (Rig, Arc<Book>) {
    let rig = rig_with_friends(
        runner,
        |cfg| {
            cfg.senses[0].transports.push(TransportBinding {
                transport: "imessage".into(),
                trust_ceiling: Trust::Family,
            });
        },
        friends,
    );
    let book = Arc::new(Book {
        read: Box::new(read),
        asked: Mutex::default(),
        linked: Mutex::default(),
        fail_link: Mutex::default(),
    });
    rig.host.set_contacts(book.clone(), patience);
    (rig, book)
}

fn connected(rig: &Rig, caps: Capabilities) -> (SenseClient, Arc<Recorder>) {
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
    assert!(client.wait_connected(T));
    (client, rec)
}

fn rig_with_cards(friends: Vec<FriendRecord>, cards: Vec<Card>) -> (Rig, Arc<Book>) {
    rig_reading(friends, move |_| Ok(cards.clone()), T)
}

fn in_group(sender: &str, key: &str) -> InboundParams {
    let mut message = inbound("imessage", "group-1", sender, key, "hi");
    message.transport_meta = json!({"is_group": true, "participants": [PHONE, OTHER]});
    message
}

/// What was noted about the held message `key`, once it is held.
fn held(rig: &Rig, key: &str) -> String {
    let key = format!("stranger:chat:imessage:{key}");
    let note = || rig.store.get_side_effect(&key).unwrap();
    wait_for("the message to be held", || note().is_some());
    note().unwrap().receipt.unwrap()["reason"]
        .as_str()
        .unwrap()
        .to_string()
}

fn kit() -> FriendRecord {
    friend("kit", Trust::Friend, "imessage-handle", EMAIL)
}

#[test]
fn a_known_friend_writing_from_a_new_number_is_answered() {
    let (rig, book) = rig_with_cards(vec![kit()], vec![card("Kit", &[PHONE, EMAIL])]);
    let (client, rec) = connected(&rig, text_caps());

    client.send_inbound(&in_group(PHONE, "one")).unwrap();
    wait_for("the answer", || rec.texts().len() == 1);
    assert!(
        rec.texts()[0].starts_with("kit Friend: kit (friend_id: kit), "),
        "{:?}",
        rec.texts()
    );
    wait_for("the number to be saved", || {
        *book.linked.lock().unwrap() == [("kit".to_string(), PHONE.to_string())]
    });
    // Only the people in the chat are looked up.
    assert_eq!(book.asked.lock().unwrap()[0], [PHONE, OTHER]);

    let direct = inbound("imessage", "kit-direct", PHONE, "two", "hi again");
    client.send_inbound(&direct).unwrap();
    wait_for("the direct answer", || rec.texts().len() == 2);
    assert!(rec.texts()[1].starts_with("kit Friend"));
    assert!(rig.host.wait_idle(T));
    assert_eq!(book.asked.lock().unwrap().len(), 1, "one read serves both");
    assert_eq!(book.linked.lock().unwrap().len(), 1);
    client.shutdown();
}

#[test]
fn a_group_shows_the_names_its_family_member_saved() {
    let (rig, _) = rig_with_cards(vec![kit()], vec![card("Lee", &[OTHER])]);
    let (client, rec) = connected(&rig, text_caps());

    client.send_inbound(&in_group(EMAIL, "one")).unwrap();
    wait_for("the answer", || rec.texts().len() == 1);
    assert_eq!(
        rec.texts()[0],
        format!("kit Friend: {PHONE}, {OTHER} (saved as Lee in Pat's contacts)")
    );
    client.shutdown();
}

#[test]
fn a_saved_name_gives_nobody_trust() {
    // The record has the saved name, and none of the card's addresses.
    let (rig, book) = rig_with_cards(vec![kit()], vec![card("kit", &[PHONE])]);
    let (client, rec) = connected(&rig, text_caps());

    client.send_inbound(&in_group(PHONE, "one")).unwrap();
    let why = held(&rig, "one");
    assert!(
        why.contains("They are saved as kit in Pat's contacts"),
        "{why}"
    );
    assert!(rig.host.wait_idle(T));
    assert!(rec.texts().is_empty());
    assert!(book.linked.lock().unwrap().is_empty());
    client.shutdown();
}

/// A record the first engine made from a group's member list, with only a number for a name.
fn from_a_group(id: &str, address: &str) -> FriendRecord {
    let mut record = friend(id, Trust::Acquaintance, "imessage-handle", address);
    let group = friend(id, Trust::Acquaintance, "imessage-handle", "group:any;+;g1");
    record.external_ids.extend(group.external_ids);
    record.name = address.into();
    record
}

/// A host whose turns say who they are for, and what it asked to have placed.
fn rig_that_asks(friends: Vec<FriendRecord>, cards: Vec<Card>) -> (Rig, Arc<FnRunner>) {
    let runner = FnRunner::new(|req, _| {
        let who = req.sender.friend_id.clone().unwrap_or_default();
        TurnReply::Text(format!("{who} {:?}", req.sender.effective))
    });
    let (rig, _) = rig_running(runner.clone(), friends, move |_| Ok(cards.clone()), T);
    (rig, runner)
}

fn direct(sender: &str, key: &str) -> InboundParams {
    inbound("imessage", "direct", sender, key, "send me what you have")
}

#[test]
fn someone_known_only_from_a_group_starts_no_turn_and_the_owner_is_asked() {
    let kit = from_a_group("f-1", PHONE);
    let (rig, runner) = rig_that_asks(vec![kit], vec![card("Kit", &[PHONE])]);
    let (client, rec) = connected(&rig, text_caps());

    client.send_inbound(&direct(PHONE, "one")).unwrap();
    let why = held(&rig, "one");
    assert!(
        why.contains("a group you are both in (friend_id: f-1)"),
        "{why}"
    );
    assert!(why.contains("saved as Kit in Pat's contacts"), "{why}");
    // A heart, and talk in a group with no family member in it, start nothing and ask nothing.
    let mut heart = direct(PHONE, "two");
    heart.content_blocks = vec![ContentBlock::Reaction {
        name: "heart".into(),
        target_external_id: "m-1".into(),
    }];
    client.send_inbound(&heart).unwrap();
    client.send_inbound(&in_group(PHONE, "three")).unwrap();
    held(&rig, "three");
    assert!(rig.host.wait_idle(T));
    assert!(rec.texts().is_empty(), "{:?}", rec.texts());
    let asked = (
        PHONE.to_string(),
        Some("saved as Kit in Pat's contacts".to_string()),
        Some("f-1".to_string()),
    );
    assert_eq!(*runner.unplaced.lock().unwrap(), [asked]);
    client.shutdown();
}

#[test]
fn a_family_member_in_the_group_vouches_for_them_there_only() {
    let pat = friend("pat", Trust::Family, "imessage-handle", OTHER);
    let (rig, runner) = rig_that_asks(vec![from_a_group("f-1", PHONE), pat], Vec::new());
    let (client, rec) = connected(&rig, text_caps());

    client.send_inbound(&in_group(PHONE, "one")).unwrap();
    wait_for("the answer in the group", || rec.texts().len() == 1);
    assert_eq!(rec.texts()[0], "f-1 Acquaintance");
    client.send_inbound(&direct(PHONE, "two")).unwrap();
    held(&rig, "two");
    // When the sense can't say who is in a group, nobody is known to vouch, and the owner is asked.
    let mut unlisted = in_group(PHONE, "unlisted");
    unlisted.transport_meta = json!({"is_group": true, "participants": []});
    client.send_inbound(&unlisted).unwrap();
    held(&rig, "unlisted");
    // Somebody the agent has no record for is still a stranger there.
    client
        .send_inbound(&in_group("+15550100009", "three"))
        .unwrap();
    held(&rig, "three");
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts().len(), 1, "{:?}", rec.texts());
    assert_eq!(runner.unplaced.lock().unwrap().len(), 2);
    client.shutdown();
}

#[test]
fn someone_shut_out_stays_out_though_their_card_fits_a_friend() {
    let shut_out = FriendRecord {
        admission_state: Some("revoked".into()),
        ..from_a_group("f-1", PHONE)
    };
    let cards = vec![card("Kit", &[PHONE, EMAIL])];
    // Shutting someone out leaves the trust they had on their record.
    let mut was_family = friend("dad", Trust::Family, "imessage-handle", OTHER);
    was_family.admission_state = Some("revoked".into());
    let (rig, runner) = rig_that_asks(vec![shut_out, kit(), was_family], cards);
    let (client, rec) = connected(&rig, text_caps());
    for (key, sender) in [("one", PHONE), ("two", OTHER)] {
        client.send_inbound(&direct(sender, key)).unwrap();
        held(&rig, key);
        client
            .send_inbound(&in_group(sender, &format!("{key}-group")))
            .unwrap();
        held(&rig, &format!("{key}-group"));
    }
    assert!(rig.host.wait_idle(T));
    assert!(rec.texts().is_empty() && runner.unplaced.lock().unwrap().is_empty());
    client.shutdown();
}

/// A clinic's number on a friend's card was shut out as a caller. The friend wasn't.
#[test]
fn a_number_shut_out_elsewhere_on_a_friends_card_keeps_no_friend_out() {
    let mut clinic = friend("clinic", Trust::Stranger, "phone", OTHER);
    clinic.admission_state = Some("revoked".into());
    let (rig, _) = rig_that_asks(
        vec![clinic, kit()],
        vec![card("Kit", &[PHONE, OTHER, EMAIL])],
    );
    let (client, rec) = connected(&rig, text_caps());
    client.send_inbound(&direct(PHONE, "one")).unwrap();
    wait_for("the answer", || rec.texts().len() == 1);
    assert_eq!(rec.texts()[0], "kit Friend");
    client.shutdown();
}

/// Saved to the friend, the number would let whoever was shut out in as them from then on.
#[test]
fn a_number_shut_out_as_a_caller_is_saved_to_no_friend() {
    for sender in [PHONE, EMAIL] {
        let mut shut_out = friend("out", Trust::Stranger, "phone", PHONE);
        shut_out.admission_state = Some("revoked".into());
        let cards = vec![card("Kit", &[PHONE, OTHER, EMAIL])];
        let (rig, book) = rig_with_cards(vec![shut_out, kit()], cards);
        let (client, _) = connected(&rig, text_caps());
        client.send_inbound(&direct(sender, "one")).unwrap();
        // The addresses are saved in the card's order, so the number's turn has passed by now.
        let saved = || book.linked.lock().unwrap().clone();
        wait_for("the other number to be saved", || !saved().is_empty());
        assert!(rig.host.wait_idle(T));
        let only = [("kit".to_string(), OTHER.to_string())];
        assert_eq!(saved(), only, "{sender}");
        client.shutdown();
    }
}

/// Their file has the number for calls, and their card has a friend's email too.
#[test]
fn someone_shut_out_by_phone_is_no_friend_by_their_card() {
    let one = || vec![card("Kit", &[PHONE, EMAIL])];
    let two = || vec![card("Kit", &[PHONE]), card("Kit S.", &[PHONE])];
    for (provider, number, cards) in [
        ("phone", PHONE, one()),
        ("voice_pstn", "+1 (555) 010-0001", one()),
        ("phone", PHONE, two()),
        ("phone", PHONE, Vec::new()),
    ] {
        // The number may have been saved to the friend before it was shut out.
        let mut had_it = kit();
        let saved = friend("kit", Trust::Friend, "imessage-handle", PHONE);
        had_it.external_ids.extend(saved.external_ids);
        for kit in [kit(), had_it] {
            let mut shut_out = friend("out", Trust::Stranger, provider, number);
            shut_out.admission_state = Some("revoked".into());
            let pat = friend("pat", Trust::Family, "imessage-handle", OTHER);
            let friends = vec![shut_out, kit, pat, from_a_group("f-1", PHONE)];
            let (rig, runner) = rig_that_asks(friends, cards.clone());
            let (client, rec) = connected(&rig, text_caps());
            client.send_inbound(&direct(PHONE, "one")).unwrap();
            held(&rig, "one");
            client.send_inbound(&in_group(PHONE, "two")).unwrap();
            held(&rig, "two");
            assert!(rig.host.wait_idle(T));
            assert!(rec.texts().is_empty(), "{provider}: {:?}", rec.texts());
            let asked = runner.unplaced.lock().unwrap().clone();
            assert!(asked.is_empty(), "{provider}: {asked:?}");
            client.shutdown();
        }
    }
}

#[test]
fn once_somebody_vouches_for_them_they_are_answered() {
    let vouched = FriendRecord {
        admission_state: Some("active".into()),
        ..from_a_group("f-1", PHONE)
    };
    // A friend is one whether or not they share a group, and so is an acquaintance who shares none.
    let mut pal = from_a_group("pal", OTHER);
    pal.trust_level = Trust::Friend;
    let made = friend("made", Trust::Acquaintance, "imessage-handle", EMAIL);
    let (rig, runner) = rig_that_asks(vec![vouched, pal, made], Vec::new());
    let (client, rec) = connected(&rig, text_caps());

    for (n, (sender, answer)) in [
        (PHONE, "f-1 Acquaintance"),
        (OTHER, "pal Friend"),
        (EMAIL, "made Acquaintance"),
    ]
    .into_iter()
    .enumerate()
    {
        client
            .send_inbound(&direct(sender, &format!("m{n}")))
            .unwrap();
        wait_for("the answer", || rec.texts().len() == n + 1);
        assert_eq!(rec.texts()[n], answer);
    }
    assert!(runner.unplaced.lock().unwrap().is_empty());
    client.shutdown();
}

#[test]
fn a_friend_is_known_by_their_card_though_a_group_gave_their_number_a_record() {
    let records = vec![from_a_group("f-1", PHONE), kit()];
    let (rig, runner) = rig_that_asks(records, vec![card("Kit", &[PHONE, EMAIL])]);
    let (client, rec) = connected(&rig, text_caps());

    client.send_inbound(&direct(PHONE, "one")).unwrap();
    wait_for("the answer", || rec.texts().len() == 1);
    assert_eq!(rec.texts()[0], "kit Friend");
    assert!(runner.unplaced.lock().unwrap().is_empty());
    client.shutdown();
}

#[test]
fn the_owner_is_asked_only_about_people_they_may_know() {
    let shut_out = FriendRecord {
        admission_state: Some("revoked".into()),
        ..from_a_group("f-1", OTHER)
    };
    let third = "+15550100003";
    let cards = vec![card("Lee", &[third]), card("Sam", &[OTHER])];
    let (rig, runner) = rig_that_asks(vec![shut_out], cards);
    let (client, rec) = connected(&rig, text_caps());

    // Nobody anyone knows, someone shut out, and someone new who is in the contacts.
    for (key, sender) in [("one", PHONE), ("two", OTHER), ("three", third)] {
        client.send_inbound(&direct(sender, key)).unwrap();
        held(&rig, key);
    }
    assert!(rig.host.wait_idle(T));
    assert!(rec.texts().is_empty());
    let asked = runner.unplaced.lock().unwrap().clone();
    let lee = Some("saved as Lee in Pat's contacts".to_string());
    assert_eq!(asked, [(third.to_string(), lee, None)]);
    client.shutdown();
}

#[test]
fn a_group_shows_the_saved_name_of_someone_it_gave_a_record() {
    let records = vec![kit(), from_a_group("f-2", OTHER)];
    let (rig, _) = rig_with_cards(records, vec![card("Lee", &[OTHER])]);
    let (client, rec) = connected(&rig, text_caps());

    client.send_inbound(&in_group(EMAIL, "one")).unwrap();
    wait_for("the answer", || rec.texts().len() == 1);
    assert_eq!(
        rec.texts()[0],
        format!("kit Friend: {PHONE}, {OTHER} (friend_id: f-2; saved as Lee in Pat's contacts)")
    );
    client.shutdown();
}

#[test]
fn an_unnamed_card_still_identifies_a_friend_without_a_saved_name_label() {
    let contacts = directory(T, |_| Ok(vec![card("", &[PHONE, EMAIL])]));
    contacts.look_up(PHONE, &[], 0);
    assert_eq!(contacts.lookup("imessage", PHONE).unwrap().id, "kit");
    assert!(contacts.saved_as("imessage", PHONE).is_none());
}

#[test]
fn an_unnamed_card_still_reports_ambiguous_friend_records() {
    let sam = friend("sam", Trust::Family, "imessage-handle", OTHER);
    let (rig, book) = rig_with_cards(vec![kit(), sam], vec![card("", &[PHONE, EMAIL, OTHER])]);
    let (client, rec) = connected(&rig, text_caps());

    client.send_inbound(&in_group(PHONE, "unnamed")).unwrap();
    let why = held(&rig, "unnamed");
    assert!(
        why.contains("that card fits more than one friend record, kit (friend_id: kit) and sam (friend_id: sam), so nothing was merged"),
        "{why}"
    );
    assert!(
        !why.contains("They are") && !why.contains("saved as"),
        "{why}"
    );
    assert!(!why.contains(". ;"), "{why}");
    assert!(rig.host.wait_idle(T));
    assert!(rec.texts().is_empty());
    assert!(book.linked.lock().unwrap().is_empty());
    client.shutdown();
}

#[test]
fn two_possible_matches_merge_nothing() {
    let sam = friend("sam", Trust::Family, "imessage-handle", "+15550100003");
    let cards = vec![card("Kit", &[PHONE, EMAIL, "+15550100003"])];
    let (rig, book) = rig_with_cards(vec![kit(), sam], cards);
    let (client, rec) = connected(&rig, text_caps());

    client.send_inbound(&in_group(PHONE, "one")).unwrap();
    let why = held(&rig, "one");
    assert!(
        why.contains("kit (friend_id: kit) and sam (friend_id: sam), so nothing was merged"),
        "{why}"
    );
    // Two people's cards hold the address they share: it says nothing of which one wrote.
    let shared = vec![card("Kit", &[PHONE, EMAIL]), card("Lee", &[PHONE])];
    let (shared, shared_book) = rig_with_cards(vec![kit()], shared);
    let (other_client, other_rec) = connected(&shared, text_caps());
    other_client.send_inbound(&in_group(PHONE, "one")).unwrap();
    let why = held(&shared, "one");
    assert!(why.contains("saved as Kit and as Lee"), "{why}");

    assert!(rig.host.wait_idle(T) && shared.host.wait_idle(T));
    assert!(rec.texts().is_empty() && other_rec.texts().is_empty());
    assert!(book.linked.lock().unwrap().is_empty());
    assert!(shared_book.linked.lock().unwrap().is_empty());
    client.shutdown();
    other_client.shutdown();
}

#[test]
fn a_shared_address_gives_nobody_anothers_trust() {
    let dad = friend("dad", Trust::Family, "imessage-handle", EMAIL);
    let shared = |phone: &str| Card {
        shared: vec![EMAIL.into()],
        ..card("Dad", &[phone])
    };
    let cards = vec![shared("+15550100003"), shared(PHONE)];
    let (rig, book) = rig_with_cards(vec![dad], cards);
    let (client, rec) = connected(&rig, text_caps());

    let mut message = in_group(PHONE, "one");
    message.transport_meta["participants"] = json!([PHONE, EMAIL]);
    client.send_inbound(&message).unwrap();
    held(&rig, "one");
    // The record that has it is still its own.
    message = in_group(EMAIL, "two");
    client.send_inbound(&message).unwrap();
    wait_for("the answer", || rec.texts().len() == 1);
    assert!(rec.texts()[0].starts_with("dad Family"));
    assert!(rig.host.wait_idle(T));
    assert!(book.linked.lock().unwrap().is_empty());
    client.shutdown();
}

/// The friends and their cards on their own, for a test that sets the time.
fn directory(
    patience: Duration,
    read: impl Fn(&[String]) -> Result<Vec<Card>, String> + Send + Sync + 'static,
) -> SavedContacts {
    let contacts = SavedContacts::new(Arc::new(StaticFriends(vec![kit()])));
    let book = Book {
        read: Box::new(read),
        asked: Mutex::default(),
        linked: Mutex::default(),
        fail_link: Mutex::default(),
    };
    contacts.read_from(Arc::new(book), patience);
    contacts
}

#[test]
fn contacts_that_failed_are_read_again_a_minute_later() {
    let up = Arc::new(Mutex::new(false));
    let is_up = Arc::clone(&up);
    let contacts = directory(T, move |_| match *is_up.lock().unwrap() {
        true => Ok(vec![card("Kit", &[PHONE, EMAIL])]),
        false => Err("asleep".to_string()),
    });
    let found = |now_ms| {
        contacts.look_up(PHONE, &[], now_ms);
        contacts.lookup("imessage", PHONE).map(|f| f.id)
    };
    assert_eq!(found(0), None);
    *up.lock().unwrap() = true;
    assert_eq!(found(59_999), None);
    assert_eq!(found(60_000).as_deref(), Some("kit"));
}

#[test]
fn a_failed_address_link_is_tried_again() {
    let contacts = SavedContacts::new(Arc::new(StaticFriends(vec![kit()])));
    let book = Arc::new(Book {
        read: Box::new(|_| Ok(vec![card("Kit", &[PHONE, EMAIL])])),
        asked: Mutex::default(),
        linked: Mutex::default(),
        fail_link: Mutex::new(true),
    });
    contacts.read_from(book.clone(), T);
    contacts.look_up(PHONE, &[], 0);
    wait_for("the failed link attempt", || {
        !book.linked.lock().unwrap().is_empty()
    });
    *book.fail_link.lock().unwrap() = false;
    wait_for("the link to be retried", || {
        contacts.look_up(PHONE, &[], 60_000);
        book.linked.lock().unwrap().len() == 2
    });
    contacts.look_up(PHONE, &[], 60_001);
    assert_eq!(book.linked.lock().unwrap().len(), 2);
}

#[test]
fn failed_address_saves_wait_a_minute_before_trying_again() {
    let contacts = SavedContacts::new(Arc::new(StaticFriends(vec![kit()])));
    let book = Arc::new(Book {
        read: Box::new(|_| Ok(vec![card("Kit", &[PHONE, EMAIL])])),
        asked: Mutex::default(),
        linked: Mutex::default(),
        fail_link: Mutex::new(true),
    });
    contacts.read_from(book.clone(), T);
    contacts.look_up(PHONE, &[], 0);
    wait_for("the first failed save", || {
        book.linked.lock().unwrap().len() == 1
    });
    for now in [1, 10_000, 30_000, 59_999] {
        contacts.look_up(PHONE, &[], now);
    }
    assert_eq!(book.linked.lock().unwrap().len(), 1);
    wait_for("the next failed save", || {
        contacts.look_up(PHONE, &[], 60_000);
        book.linked.lock().unwrap().len() == 2
    });
    for now in [60_001, 90_000, 119_999] {
        contacts.look_up(PHONE, &[], now);
    }
    assert_eq!(book.linked.lock().unwrap().len(), 2);
}

#[test]
fn failed_address_saves_are_throttled_across_turns() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("staging")).unwrap();
    let clock = Arc::new(ouro_core::exec::ManualClock::new(1_000_000));
    let mut cfg = config(dir.path());
    cfg.senses[0].transports.push(TransportBinding {
        transport: "imessage".into(),
        trust_ceiling: Trust::Family,
    });
    let host = ouro_sense_host::host::Host::new(ouro_sense_host::host::HostParts {
        config: cfg,
        store: ouro_arc::ArcStore::open_bundle(dir.path()).unwrap(),
        friends: Arc::new(StaticFriends(vec![kit()])),
        runner: echo_runner(),
        clock: clock.clone(),
        telemetry: Arc::new(ouro_core::telemetry::MemorySink::default()),
    });
    let book = Arc::new(Book {
        read: Box::new(|_| Ok(vec![card("Kit", &[PHONE, EMAIL])])),
        asked: Mutex::default(),
        linked: Mutex::default(),
        fail_link: Mutex::new(true),
    });
    host.set_contacts(book.clone(), T);
    let (client, rec) = connect(&host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    for (n, advance) in [0, 1, 10_000, 20_000, 29_998, 1].into_iter().enumerate() {
        clock.advance(advance);
        client
            .send_inbound(&inbound(
                "imessage",
                EMAIL,
                EMAIL,
                &format!("turn-{n}"),
                "hi",
            ))
            .unwrap();
        wait_for("the turn to answer", || rec.texts().len() == n + 1);
        assert!(host.wait_idle(T));
        if n == 0 {
            wait_for("the first save to fail", || {
                !book.linked.lock().unwrap().is_empty()
            });
        }
    }
    wait_for("the later retry", || book.linked.lock().unwrap().len() >= 2);
    assert_eq!(book.linked.lock().unwrap().len(), 2);
    client.shutdown();
}

struct CountingFriends {
    friends: Mutex<StaticFriends>,
    reads: AtomicUsize,
    hold_warm_save: AtomicBool,
    warm_save: Gate,
}

impl FriendDirectory for CountingFriends {
    fn lookup_in_tenant(
        &self,
        transport: &str,
        external_id: &str,
        tenant: Option<&str>,
    ) -> Option<FriendRecord> {
        self.friends
            .lock()
            .unwrap()
            .lookup_in_tenant(transport, external_id, tenant)
    }

    fn records(&self) -> Vec<FriendRecord> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if self.hold_warm_save.swap(false, Ordering::SeqCst) {
            self.warm_save.pass();
        }
        self.friends.lock().unwrap().records()
    }
}

#[test]
fn after_a_turn_only_that_imessage_chats_cards_are_saved_in_one_pass() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("staging")).unwrap();
    let directory = Arc::new(CountingFriends {
        friends: Mutex::new(StaticFriends(vec![
            friend("pat", Trust::Family, "imessage", OTHER),
            friend("pat", Trust::Family, "chat-dm", "pat"),
            friend("new", Trust::Friend, "imessage", "new@example.test"),
        ])),
        reads: AtomicUsize::new(0),
        hold_warm_save: AtomicBool::new(false),
        warm_save: Gate::default(),
    });
    let new_read = Arc::new(Gate::default());
    let reading = new_read.clone();
    let book = Arc::new(Book {
        read: Box::new(move |asked| {
            if asked.iter().any(|a| a == "new@example.test") {
                reading.pass();
            }
            let mut cards = vec![
                card("Kit", &[PHONE, EMAIL]),
                card("Pat", &[OTHER, "warm@example.test"]),
            ];
            cards.extend(asked.iter().filter(|a| a.starts_with("person")).map(|a| {
                if a == "person0@example.test" {
                    card(a, &[a, "else@example.test"])
                } else {
                    card(a, &[a])
                }
            }));
            Ok(cards)
        }),
        asked: Mutex::default(),
        linked: Mutex::default(),
        fail_link: Mutex::default(),
    });
    let at_turn = Arc::new(Mutex::new(Vec::new()));
    let (counts, friends) = (at_turn.clone(), directory.clone());
    let warm_book = book.clone();
    let runner = FnRunner::new(move |req, _| {
        if req.text.contains("warm") {
            wait_for("the warm card to be saved", || {
                warm_book
                    .linked
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(_, a)| a == "warm@example.test")
            });
            friends.hold_warm_save.store(true, Ordering::SeqCst);
        }
        if req.text.contains("create") {
            friends
                .friends
                .lock()
                .unwrap()
                .0
                .push(friend("kit", Trust::Friend, "imessage", PHONE));
            friends.friends.lock().unwrap().0.push(friend(
                "other",
                Trust::Friend,
                "imessage",
                "person0@example.test",
            ));
        }
        counts
            .lock()
            .unwrap()
            .push(friends.reads.load(Ordering::SeqCst));
        TurnReply::Text("ok".into())
    });
    let mut cfg = config(dir.path());
    cfg.senses[0].transports.push(TransportBinding {
        transport: "imessage".into(),
        trust_ceiling: Trust::Family,
    });
    let store = ouro_arc::ArcStore::open_bundle(dir.path()).unwrap();
    let sink = Arc::new(ouro_core::telemetry::MemorySink::default());
    let host = ouro_sense_host::host::Host::new(ouro_sense_host::host::HostParts {
        config: cfg,
        store: store.clone(),
        friends: directory.clone(),
        runner,
        clock: Arc::new(ouro_core::exec::SystemClock),
        telemetry: sink.clone(),
    });
    let rig = Rig {
        dir,
        host,
        store,
        sink,
    };
    rig.host.set_contacts(book.clone(), T);
    let (client, rec) = connected(&rig, text_caps());
    let mut warm = inbound("imessage", "warm", OTHER, "warm", "warm");
    let mut people: Vec<String> = (0..80).map(|n| format!("person{n}@example.test")).collect();
    people.extend([OTHER.into(), PHONE.into()]);
    warm.transport_meta = json!({"is_group": true, "participants": people});
    client.send_inbound(&warm).unwrap();
    wait_for("warm answer", || rec.texts().len() == 1);
    assert!(rig.host.wait_idle(T));
    directory.warm_save.wait_reached(1);
    directory.warm_save.release();

    let mut message = in_group(OTHER, "create");
    message.transport_meta["participants"] = json!([OTHER, PHONE, "new@example.test"]);
    message.content_blocks = vec![ouro_sense_sdk::ContentBlock::Text {
        text: "create".into(),
    }];
    client.send_inbound(&message).unwrap();
    new_read.wait_reached(1);
    wait_for("new record address", || {
        book.linked.lock().unwrap().iter().any(|(_, a)| a == EMAIL)
    });
    assert!(rig.host.wait_idle(T));
    let during = at_turn.lock().unwrap()[1];
    assert_eq!(book.linked.lock().unwrap().len(), 2);
    let imessage_reads = directory.reads.load(Ordering::SeqCst) - during;

    client
        .send_inbound(&inbound("chat-dm", "other", "pat", "other", "hi"))
        .unwrap();
    wait_for("other answer", || rec.texts().len() == 3);
    assert!(rig.host.wait_idle(T));
    let during = at_turn.lock().unwrap()[2];
    let other_reads = directory.reads.load(Ordering::SeqCst) - during;
    new_read.release();
    client.shutdown();
    assert!(imessage_reads <= 1, "{imessage_reads} record reads");
    assert_eq!(other_reads, 0);
}

#[test]
fn a_turn_completes_even_when_saving_its_cards_is_slow() {
    struct SlowFriends {
        armed: AtomicBool,
        gate: Gate,
        friends: StaticFriends,
    }
    impl FriendDirectory for SlowFriends {
        fn lookup_in_tenant(
            &self,
            transport: &str,
            external_id: &str,
            tenant: Option<&str>,
        ) -> Option<FriendRecord> {
            self.friends
                .lookup_in_tenant(transport, external_id, tenant)
        }

        fn records(&self) -> Vec<FriendRecord> {
            if self.armed.swap(false, Ordering::SeqCst) {
                self.gate.pass();
            }
            self.friends.records()
        }
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("staging")).unwrap();
    let friends = Arc::new(SlowFriends {
        armed: AtomicBool::new(false),
        gate: Gate::default(),
        friends: StaticFriends(vec![kit()]),
    });
    let in_turn = friends.clone();
    let runner = FnRunner::new(move |_, _| {
        in_turn.armed.store(true, Ordering::SeqCst);
        TurnReply::Text("ok".into())
    });
    let mut cfg = config(dir.path());
    cfg.senses[0].transports.push(TransportBinding {
        transport: "imessage".into(),
        trust_ceiling: Trust::Family,
    });
    let store = ouro_arc::ArcStore::open_bundle(dir.path()).unwrap();
    let host = ouro_sense_host::host::Host::new(ouro_sense_host::host::HostParts {
        config: cfg,
        store,
        friends: friends.clone(),
        runner,
        clock: Arc::new(ouro_core::exec::SystemClock),
        telemetry: Arc::new(ouro_core::telemetry::MemorySink::default()),
    });
    let book = Arc::new(Book {
        read: Box::new(|_| Ok(vec![card("Kit", &[PHONE, EMAIL])])),
        asked: Mutex::default(),
        linked: Mutex::default(),
        fail_link: Mutex::default(),
    });
    host.set_contacts(book, T);
    let (client, rec) = connect(&host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    client
        .send_inbound(&inbound("imessage", EMAIL, EMAIL, "slow-save", "hi"))
        .unwrap();
    wait_for("the answer", || rec.texts().len() == 1);
    friends.gate.wait_reached(1);
    // Less than the gate holds the save, so a turn that waited for it is seen.
    let idle = host.wait_idle(Duration::from_secs(10));
    friends.armed.store(false, Ordering::SeqCst);
    friends.gate.release();
    client.shutdown();
    assert!(idle, "the turn waited for contact saving");
}

#[test]
fn a_known_senders_slow_card_saves_its_addresses_without_another_message() {
    let ready = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let reading = Arc::clone(&ready);
    let contacts = SavedContacts::new(Arc::new(StaticFriends(vec![kit()])));
    let book = Arc::new(Book {
        read: Box::new(move |_| {
            let (ready, changed) = &*reading;
            let mut ready = ready.lock().unwrap();
            while !*ready {
                ready = changed.wait(ready).unwrap();
            }
            Ok(vec![card("Kit", &[PHONE, EMAIL])])
        }),
        asked: Mutex::default(),
        linked: Mutex::default(),
        fail_link: Mutex::default(),
    });
    contacts.read_from(book.clone(), T);
    contacts.look_up(EMAIL, &[], 0);
    assert!(book.linked.lock().unwrap().is_empty());
    *ready.0.lock().unwrap() = true;
    ready.1.notify_all();
    wait_for("the completed card to save its number", || {
        *book.linked.lock().unwrap() == [("kit".to_string(), PHONE.to_string())]
    });
}

#[test]
fn a_record_created_during_a_turn_gets_its_card_addresses_without_another_message() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("staging")).unwrap();
    let friends = dir.path().join("friends");
    std::fs::create_dir_all(&friends).unwrap();
    let pat = json!({
        "id": "pat", "name": "Pat", "trustLevel": "family", "kind": "human",
        "externalIds": [{"provider": "imessage-handle", "externalId": OTHER},
                        {"provider": "local", "externalId": "pat"}],
    });
    std::fs::write(friends.join("pat.json"), pat.to_string()).unwrap();
    let runner = FnRunner::new(move |_, _| {
        let kit = json!({
            "id": "kit", "name": "Kit", "trustLevel": "friend",
            "externalIds": [{"provider": "imessage-handle", "externalId": PHONE}],
        });
        std::fs::write(friends.join("kit.json"), kit.to_string()).unwrap();
        TurnReply::Text("Kit's record was created".into())
    });
    let mut cfg = config(dir.path());
    cfg.senses[0].transports.push(TransportBinding {
        transport: "imessage".into(),
        trust_ceiling: Trust::Family,
    });
    let store = ouro_arc::ArcStore::open_bundle(dir.path()).unwrap();
    let sink = Arc::new(ouro_core::telemetry::MemorySink::default());
    let host = ouro_sense_host::host::Host::new(ouro_sense_host::host::HostParts {
        config: cfg,
        store: store.clone(),
        friends: Arc::new(BundleFriends::new(dir.path())),
        runner,
        clock: Arc::new(ouro_core::exec::SystemClock),
        telemetry: sink.clone(),
    });
    let rig = Rig {
        dir,
        host,
        store,
        sink,
    };
    let book = Arc::new(Book {
        read: Box::new(|_| Ok(vec![card("Kit", &[PHONE, EMAIL])])),
        asked: Mutex::default(),
        linked: Mutex::default(),
        fail_link: Mutex::default(),
    });
    rig.host.set_contacts(book.clone(), T);
    let (client, rec) = connected(&rig, text_caps());
    client.send_inbound(&in_group(OTHER, "create-kit")).unwrap();
    wait_for("the answer", || rec.texts().len() == 1);
    assert!(rig.host.wait_idle(T));
    wait_for("the new record's email to be saved", || {
        *book.linked.lock().unwrap() == [("kit".to_string(), EMAIL.to_string())]
    });
    assert_eq!(book.asked.lock().unwrap().len(), 1);
    client.shutdown();
}

#[test]
fn a_chat_waits_at_length_once_for_contacts_that_dont_answer() {
    let patience = Duration::from_secs(5);
    let contacts = directory(patience, |_| {
        std::thread::sleep(Duration::from_secs(60));
        Ok(Vec::new())
    });
    let waited = |now_ms| {
        let from = Instant::now();
        contacts.look_up(PHONE, &[], now_ms);
        from.elapsed()
    };
    assert!(waited(0) >= patience);
    assert!(waited(1) < patience);
}

#[test]
fn a_strangers_message_waits_only_briefly_for_the_cards_of_others() {
    let patience = Duration::from_secs(5);
    let contacts = directory(patience, |asked| {
        if asked.contains(&OTHER.to_string()) {
            std::thread::sleep(Duration::from_secs(60));
        }
        Ok(Vec::new())
    });
    contacts.look_up(PHONE, &[], 0);
    let from = Instant::now();
    contacts.look_up(PHONE, &[OTHER.into()], 1);
    assert!(from.elapsed() < patience);
}

#[test]
fn the_same_person_by_email_or_phone_is_one_record() {
    let by_phone = friend("kit", Trust::Friend, "imessage-handle", PHONE);
    let (rig, book) = rig_with_cards(vec![by_phone], vec![card("Kit", &[PHONE, EMAIL])]);
    let (client, rec) = connected(&rig, text_caps());

    for (n, address) in [PHONE, EMAIL].into_iter().enumerate() {
        let message = inbound("imessage", address, address, address, "hi");
        client.send_inbound(&message).unwrap();
        wait_for("the answer", || rec.texts().len() == n + 1);
        assert!(rec.texts()[n].starts_with("kit Friend"));
    }
    wait_for("the email to be saved", || {
        *book.linked.lock().unwrap() == [("kit".to_string(), EMAIL.to_string())]
    });
    client.shutdown();
}

#[test]
fn someone_shut_out_stays_out_from_a_new_number() {
    let mut out = friend("kit", Trust::Stranger, "imessage-handle", EMAIL);
    out.admission_state = Some("revoked".into());
    let (rig, book) = rig_with_cards(vec![out], vec![card("Kit", &[PHONE, EMAIL])]);
    let (client, rec) = connected(&rig, text_caps());

    let mut message = in_group(PHONE, "one");
    message.transport_meta["admitted"] = json!(true);
    client.send_inbound(&message).unwrap();
    held(&rig, "one");
    assert!(rig.host.wait_idle(T));
    assert!(rec.texts().is_empty());
    assert!(book.linked.lock().unwrap().is_empty());
    client.shutdown();
}

#[test]
fn contacts_that_cannot_be_read_change_nothing() {
    let refused = |_: &[String]| Err("no access".to_string());
    let gate = Arc::new(Gate::default());
    let reading = gate.clone();
    let slow = move |_: &[String]| {
        reading.pass();
        Ok(vec![card("Kit", &[PHONE, EMAIL])])
    };
    let (refused_rig, refused_book) = rig_reading(vec![kit()], refused, T);
    let (slow_rig, slow_book) = rig_reading(vec![kit()], slow, Duration::from_millis(50));
    for (rig, book, gate) in [
        (refused_rig, refused_book, None),
        (slow_rig, slow_book, Some(gate)),
    ] {
        let (client, rec) = connected(&rig, text_caps());
        client.send_inbound(&in_group(PHONE, "one")).unwrap();
        let why = held(&rig, "one");
        assert!(
            why.starts_with(&format!(
                "a stranger, {PHONE}, wrote, and strangers don't start a turn. peek_session"
            )),
            "{why}"
        );
        client.send_inbound(&in_group(EMAIL, "two")).unwrap();
        wait_for("a known friend's answer", || rec.texts().len() == 1);
        assert_eq!(rec.texts()[0], format!("kit Friend: {PHONE}, {OTHER}"));
        assert!(rig.host.wait_idle(T));
        assert!(book.linked.lock().unwrap().is_empty());
        if let Some(gate) = gate {
            gate.wait_reached(2);
            gate.release();
            gate.release();
            wait_for("the late card to save its number", || {
                *book.linked.lock().unwrap() == [("kit".to_string(), PHONE.to_string())]
            });
            client.send_inbound(&in_group(PHONE, "three")).unwrap();
            wait_for("the now-known friend's answer", || rec.texts().len() == 2);
            assert_eq!(
                rec.texts()[1],
                format!("kit Friend: kit (friend_id: kit), {OTHER}")
            );
        }
        client.shutdown();
    }
}

#[test]
fn contacts_that_answer_before_the_second_message_identify_the_friend() {
    let gate = Arc::new(Gate::default());
    let reading = gate.clone();
    let (rig, book) = rig_reading(
        vec![kit()],
        move |_| {
            reading.pass();
            Ok(vec![card("Kit", &[PHONE, EMAIL])])
        },
        Duration::from_millis(50),
    );
    let (client, rec) = connected(&rig, text_caps());
    client.send_inbound(&in_group(PHONE, "one")).unwrap();
    held(&rig, "one");
    assert!(rig.host.wait_idle(T));
    gate.wait_reached(1);
    gate.release();
    gate.release();
    wait_for("the early card to save its number", || {
        *book.linked.lock().unwrap() == [("kit".to_string(), PHONE.to_string())]
    });

    client.send_inbound(&in_group(EMAIL, "two")).unwrap();
    wait_for("a known friend's answer", || rec.texts().len() == 1);
    assert_eq!(
        rec.texts()[0],
        format!("kit Friend: kit (friend_id: kit), {OTHER}")
    );
    assert!(rig.host.wait_idle(T));
    gate.wait_reached(2);
    client.shutdown();
}

#[test]
fn a_cards_addresses_read_as_imessage_writes_them() {
    for (raw, address) in [
        ("(555) 010-0001", Some(PHONE)),
        ("+1\u{a0}555\u{a0}010\u{2011}0001", Some(PHONE)),
        ("\u{202a}+44 20 7946 0000\u{202c}", Some("+442079460000")),
        (" Kit@Example.test ", Some(EMAIL)),
        // Not a whole number: no country code, a short code, an extension.
        ("020 7946 0000", None),
        ("0163 296 000", None),
        ("40404", None),
        ("555 010 0001 x12", None),
        ("", None),
    ] {
        assert_eq!(reachable_address(raw).as_deref(), address, "{raw:?}");
    }
    assert!(same_address("(555) 010-0001", PHONE));
    assert!(!same_address(PHONE, OTHER));
}

const PIP: &str = "+15550100007";

/// Messages as the iMessage sense has it: people type, and it knows who added whom to a group.
fn knows_who_added() -> Capabilities {
    Capabilities {
        typing: true,
        actions: vec![ActionName::PersonVouch.as_str().into()],
        ..text_caps()
    }
}

/// `sender` writes `text` in a group of Kit and Pip.
fn kit_and_pip(sender: &str, key: &str, text: &str) -> InboundParams {
    let mut message = inbound("imessage", "group-1", sender, key, text);
    message.transport_meta = json!({"is_group": true, "participants": [EMAIL, PIP]});
    message
}

/// Runs `said` as what Kit asks for while his own turn in `message`'s chat runs.
fn while_kit_is_answered(
    message: &InboundParams,
    said: impl Fn(&ouro_sense_host::host::Host, &str) + Send + Sync + 'static,
) {
    let host: Arc<Mutex<Option<ouro_sense_host::host::Host>>> = Arc::default();
    let inner = Arc::clone(&host);
    let runner = FnRunner::new(move |req, _| {
        said(inner.lock().unwrap().as_ref().unwrap(), &req.session_id);
        TurnReply::Text("done".into())
    });
    let (rig, _) = rig_running(runner, vec![kit()], |_| Ok(Vec::new()), T);
    *host.lock().unwrap() = Some(rig.host.clone());
    let (client, rec) = connected(&rig, knows_who_added());
    client.send_inbound(message).unwrap();
    wait_for("the answer", || rec.texts().len() == 1);
    assert_eq!(rec.texts()[0], "done");
    client.shutdown();
    *host.lock().unwrap() = None;
}

#[test]
fn adding_somebody_to_a_group_vouches_for_them_there() {
    let (rig, _) = rig_that_asks(vec![kit()], Vec::new());
    let (client, rec) = connected(&rig, knows_who_added());
    *rec.action_result.lock().unwrap() = Some(json!({"known": false, "added_by": EMAIL}));

    client
        .send_inbound(&kit_and_pip(PIP, "one", "What time is dinner?"))
        .unwrap();
    wait_for("the answer in the group", || rec.texts().len() == 1);
    assert_eq!(rec.texts()[0], " Acquaintance");

    // The same number, writing directly, is still a stranger's, and nobody is asked who added it.
    let asked = rec.executed.lock().unwrap().len();
    client.send_inbound(&direct(PIP, "two")).unwrap();
    held(&rig, "two");
    assert_eq!(rec.executed.lock().unwrap().len(), asked);

    // So is somebody in a group that Kit has left, or that a stranger added them to.
    let mut left = kit_and_pip(PIP, "three", "And now?");
    left.transport_meta["participants"] = json!([OTHER, PIP]);
    client.send_inbound(&left).unwrap();
    held(&rig, "three");
    *rec.action_result.lock().unwrap() = Some(json!({"known": false, "added_by": OTHER}));
    client
        .send_inbound(&kit_and_pip(PIP, "four", "And now?"))
        .unwrap();
    held(&rig, "four");
    assert!(rig.host.wait_idle(T));
    let answered = rec
        .texts()
        .iter()
        .filter(|t| t.contains("Acquaintance"))
        .count();
    assert_eq!(answered, 1, "{:?}", rec.texts());
    client.shutdown();
}

#[test]
fn a_stranger_gets_one_line_once() {
    let (rig, _) = rig_that_asks(vec![kit()], Vec::new());
    let caps = Capabilities {
        typing: true,
        ..text_caps()
    };
    let (client, rec) = connected(&rig, caps);
    for key in ["one", "two"] {
        client.send_inbound(&direct(PIP, key)).unwrap();
        let why = held(&rig, key);
        assert!(why.contains("They were told, once"), "{why}");
    }
    assert_eq!(rec.texts().len(), 1, "{:?}", rec.texts());
    assert!(
        rec.texts()[0].contains("people I know"),
        "{:?}",
        rec.texts()
    );

    // In a group, only when they speak to the agent, and once however often they do.
    client
        .send_inbound(&kit_and_pip(PIP, "three", "Anyone hungry?"))
        .unwrap();
    held(&rig, "three");
    assert_eq!(rec.texts().len(), 1, "{:?}", rec.texts());
    for key in ["four", "five"] {
        client
            .send_inbound(&kit_and_pip(PIP, key, "testagent, what time is dinner?"))
            .unwrap();
        held(&rig, key);
    }
    assert_eq!(rec.texts().len(), 2, "{:?}", rec.texts());

    // A heart needs no answer, and a short code reads none.
    let mut heart = inbound("imessage", "other", OTHER, "six", "");
    heart.content_blocks = vec![ContentBlock::Reaction {
        name: "heart".into(),
        target_external_id: "m-1".into(),
    }];
    client.send_inbound(&heart).unwrap();
    client
        .send_inbound(&inbound("imessage", "bank", "24273", "seven", "Your code"))
        .unwrap();
    held(&rig, "seven");
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts().len(), 2, "{:?}", rec.texts());
    client.shutdown();
}

/// An outage can bring in days of them at once.
#[test]
fn a_stranger_is_not_told_days_later() {
    let (rig, _) = rig_that_asks(vec![kit()], Vec::new());
    let caps = Capabilities {
        typing: true,
        ..text_caps()
    };
    let (client, rec) = connected(&rig, caps);
    let now = SystemClock.now_ms();
    for (key, sender, days) in [("old", OTHER, 2), ("new", PIP, 0)] {
        let mut message = inbound("imessage", key, sender, key, "Hello?");
        message.sent_at = now - days * 24 * 60 * 60 * 1000;
        client.send_inbound(&message).unwrap();
        let why = held(&rig, key);
        assert_eq!(why.contains("They were told"), key == "new", "{why}");
    }
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts().len(), 1, "{:?}", rec.texts());
    client.shutdown();
}

/// Telegram doesn't say who is in a group, so a word holds in each group it was given in.
#[test]
fn a_word_given_in_two_groups_holds_in_both() {
    let host: Arc<Mutex<Option<ouro_sense_host::host::Host>>> = Arc::default();
    let inner = Arc::clone(&host);
    let runner = FnRunner::new(move |req, _| {
        if req.sender.effective < Trust::Friend {
            return TurnReply::Text("hello Pip".into());
        }
        let host = inner.lock().unwrap().clone().unwrap();
        TurnReply::Text(match host.vouch(&req.session_id, "pip", false) {
            Ok(said) => format!("only here: {}", said.only_here),
            Err(why) => why,
        })
    });
    let kit = friend("kit", Trust::Friend, "telegram", "kit");
    let rig = rig_with_friends(
        runner,
        |cfg| {
            cfg.senses[0].transports.push(TransportBinding {
                transport: "telegram".into(),
                trust_ceiling: Trust::Family,
            });
        },
        vec![kit],
    );
    *host.lock().unwrap() = Some(rig.host.clone());
    let (client, rec) = connected(&rig, text_caps());
    let says = |chat: &str, group: bool, who: &str, key: &str| {
        let mut message = inbound("telegram", chat, who, key, "hi");
        message.transport_meta = json!({"is_group": group});
        client.send_inbound(&message).unwrap();
    };
    says("kit", false, "kit", "k-0");
    wait_for("the refusal", || rec.texts().len() == 1);
    assert!(rec.texts()[0].contains("say it there"), "{:?}", rec.texts());
    for (n, chat) in ["a", "b"].into_iter().enumerate() {
        says(chat, true, "kit", &format!("k-{chat}"));
        wait_for("the word", || rec.texts().len() == n + 2);
        assert_eq!(rec.texts()[n + 1], "only here: true");
    }
    for (n, chat) in ["a", "b"].into_iter().enumerate() {
        says(chat, true, "pip", &format!("p-{chat}"));
        wait_for("Pip's answer", || rec.texts().len() == n + 4);
    }
    says("c", true, "pip", "p-c");
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts().len(), 5, "{:?}", rec.texts());
    client.shutdown();
    *host.lock().unwrap() = None;
}

#[test]
fn a_claim_about_who_i_am_changes_nothing() {
    let (rig, _) = rig_that_asks(vec![kit()], Vec::new());
    let (client, rec) = connected(&rig, knows_who_added());
    *rec.action_result.lock().unwrap() = Some(json!({"known": false}));
    for (key, claim) in [("one", "testagent, I'm with Kit"), ("two", "I am Kit")] {
        client.send_inbound(&kit_and_pip(PIP, key, claim)).unwrap();
        held(&rig, key);
    }
    client.send_inbound(&direct(PIP, "three")).unwrap();
    held(&rig, "three");
    assert!(rig.host.wait_idle(T));
    let turns = rec
        .texts()
        .iter()
        .filter(|t| t.contains("Acquaintance"))
        .count();
    assert_eq!(turns, 0, "{:?}", rec.texts());
    client.shutdown();
}

#[test]
fn a_word_for_somebody_is_refused_where_it_cannot_hold() {
    while_kit_is_answered(&direct(EMAIL, "one"), |host, chat| {
        let refused = |chat: &str, who: &str| host.vouch(chat, who, false).unwrap_err();
        assert!(refused(chat, "Pip").contains("isn't a whole phone number"));
        assert!(refused(chat, EMAIL).contains("can write to you already"));
        assert!(refused("cli:main", PIP).contains("only somebody you know as a friend"));
        assert!(
            host.vouch(chat, PIP, true)
                .unwrap_err()
                .contains("gave no word")
        );
        // Said twice, it is kept once, and taken back once.
        for _ in 0..2 {
            assert_eq!(host.vouch(chat, PIP, false).unwrap().by, "kit");
        }
        host.vouch(chat, PIP, true).unwrap();
        assert!(host.vouch(chat, PIP, true).is_err());
    });
}

/// Only the sense can say who brought them, and it is asked once their own turn comes.
#[test]
fn nobody_unproven_is_read_by_a_running_turn() {
    let gate = Arc::<Gate>::default();
    let at = gate.clone();
    let read = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&read);
    let runner = FnRunner::new(move |req, _| {
        if req.text.contains("wait") {
            at.pass();
            kept.lock().unwrap().extend(req.cancel.take_steering());
        }
        TurnReply::Text("ok".into())
    });
    let known = vec![kit(), from_a_group("f-1", PIP)];
    let (rig, _) = rig_running(runner, known, |_| Ok(Vec::new()), T);
    let (client, rec) = connected(&rig, knows_who_added());
    *rec.action_result.lock().unwrap() = Some(json!({"known": false}));
    let asked = kit_and_pip(EMAIL, "k-0", "");
    let from = ("scheduled:job-1", Trust::Friend);
    (rig.host)
        .put_in_chat("chat", &asked, from, None, "job:1:1", "wait: news")
        .unwrap();
    // The chat has it, so a fault in a later try of it never reads as "send it again".
    let why = (rig.host).unsent("chat", "job:1:1", "could not record it", "busy");
    assert!(why.contains("may have gone out"), "{why}");
    gate.wait_reached(1);
    for (sender, key) in [(PIP, "p-1"), (EMAIL, "k-1")] {
        client
            .send_inbound(&kit_and_pip(sender, key, &format!("words of {key}")))
            .unwrap();
        wait_for("it to come in", || {
            let key = format!("chat:imessage:{key}");
            rig.store.turn_attempt(&key).unwrap().is_some()
        });
    }
    gate.release();
    held(&rig, "p-1");
    assert!(rig.host.wait_idle(T));
    let read = read.lock().unwrap().join("\n");
    assert!(!read.contains("words of p-1"), "{read}");
    client.shutdown();
}
