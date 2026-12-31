//! The contact cards of the person whose Messages this Mac can read ([`messages::is_set_up`]), for
//! the host to know who is in an iMessage chat ([`ouro_sense_host::contacts`]).
//!
//! `imsg` gives a contact's name and no other address on their card, so the cards are read from
//! the Contacts app's own databases, and never written. Only a card with an address that was asked
//! for leaves this file. macOS lets the daemon read them once its person allows it Contacts or Full
//! Disk Access; until then nobody is found and chats go on as if there were no cards.

use crate::Daemon;
use crate::friends_living::FRIENDS_SERVER;
use crate::hands::messages;
use crate::heart::copies::For;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{CancelToken, Trust};
use ouro_sense_host::contacts::{Card, Contacts};
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, reachable_address, same_address};
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Weak;
use std::time::Duration;

/// How long a message from an unknown number waits for the cards.
/// 60 s: Claude 12-27, another Mac looks for calls every 10 s and the ask and its answer each go
/// through git, so a healthy one makes it; a guess
pub const PATIENCE: Duration = Duration::from_secs(60);

/// The cards on this Mac, or on another of the agent's machines that has some.
pub struct SavedPeople(pub Weak<Daemon>);

impl Contacts for SavedPeople {
    fn cards(&self, addresses: &[String]) -> Result<Vec<Card>, String> {
        let daemon = self.0.upgrade().ok_or("the daemon is stopping")?;
        let input = json!({"addresses": addresses});
        let here = daemon.contact_cards(&input);
        let said = match (here, daemon.copies()) {
            (Some(Ok(said)), _) => Ok(said),
            (here, Some(copies)) => {
                let cancel = CancelToken::new();
                let asked =
                    copies.ask_elsewhere(For::ContactCards, "", Trust::Family, &input, &cancel);
                asked.map(|(_, said)| said).map_err(|there| {
                    let here = here.and_then(Result::err);
                    let mut why: Vec<_> = here.into_iter().collect();
                    why.extend((!there.is_empty()).then_some(there));
                    why.join("; ")
                })
            }
            (Some(Err(why)), None) => Err(why),
            (None, None) => Err(String::new()),
        };
        let cards = said.and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()));
        // An agent with no family Messages anywhere has nothing to say about it.
        if let Err(why) = &cards
            && !why.is_empty()
        {
            log(&daemon, "contacts_unread", why);
        }
        cards
    }

    fn link(&self, friend_id: &str, address: &str) -> Result<(), String> {
        let daemon = self.0.upgrade().ok_or("the daemon is stopping")?;
        let args = json!({
            "friendId": friend_id,
            "provider": "imessage-handle",
            "externalId": address,
        });
        // Without a friends server the card still says who they are, each time.
        let tools = daemon.mcp_tools();
        // friends won't join a record made from a group to a friend's, so that one gives the
        // address up. Stopped in between, the card says who they are and this is done again.
        let friends = BundleFriends::new(daemon.bundle().root());
        let grouped = friends.lookup("imessage", address);
        if let Some(record) = grouped.filter(|f| f.only_from_a_group() && f.id != friend_id) {
            for id in &record.external_ids {
                if id.matches("imessage", address, None) {
                    let held = json!({
                        "friendId": record.id,
                        "provider": id.provider,
                        "externalId": id.external_id,
                    });
                    if let Some(Err(why)) = tools.call(FRIENDS_SERVER, "unlink_identity", held) {
                        log(&daemon, "address_not_moved", &why);
                    }
                }
            }
        }
        match tools.call(FRIENDS_SERVER, "link_identity", args) {
            Some(Ok(_)) => Ok(()),
            result => {
                let why = result
                    .and_then(Result::err)
                    .unwrap_or_else(|| "no friends server is connected".into());
                log(&daemon, "address_not_saved", &why);
                Err(why)
            }
        }
    }
}

fn log(daemon: &Daemon, event: &str, why: &str) {
    let event = TelemetryEvent::new("contacts", event, Level::Warn, daemon.clock().now_ms());
    daemon
        .telemetry_sink()
        .emit(event.attr("message", daemon.redactor().redact(why)));
}

impl Daemon {
    /// The cards here with any of `input`'s addresses, as JSON. `None` on a machine that isn't set
    /// up to read a family member's Messages.
    pub(crate) fn contact_cards(&self, input: &Value) -> Option<Result<String, String>> {
        let home = self.messages_home.as_deref();
        let home = home.filter(|home| messages::is_set_up(home))?;
        let addresses: Vec<String> =
            serde_json::from_value(input["addresses"].clone()).unwrap_or_default();
        let friends = BundleFriends::new(self.bundle().root());
        let cards = read(home, &addresses, whose(&friends, home).as_deref());
        Some(cards.and_then(|c| serde_json::to_string(&c).map_err(|e| e.to_string())))
    }
}

/// The friend whose account on this Mac `home` is.
fn whose(friends: &dyn FriendDirectory, home: &Path) -> Option<String> {
    let account = home.file_name()?.to_str()?;
    let records = friends.records();
    let found = records.into_iter().find(|f| {
        f.trust_level == Trust::Family
            && f.external_ids
                .iter()
                .any(|id| id.provider == "local" && id.external_id == account)
    });
    found.or_else(|| friends.owner()).map(|f| f.name)
}

/// A card as one of the databases has it.
struct Saved {
    book: usize,
    id: i64,
    name: String,
    addresses: Vec<String>,
}

/// The cards in `home`'s contacts with any of `addresses`, each with the addresses that nobody
/// else's card has: a landline two people share says nothing of which one it is.
fn read(home: &Path, addresses: &[String], whose: Option<&str>) -> Result<Vec<Card>, String> {
    if addresses.is_empty() {
        return Ok(Vec::new());
    }
    let books = books(home)?;
    let read = || -> rusqlite::Result<Vec<Card>> {
        let books: Vec<_> = books
            .iter()
            .map(|book| open(book))
            .collect::<Result<_, _>>()?;
        let mut selected = Vec::new();
        for (book, db) in books.iter().enumerate() {
            for (id, name, addresses) in cards_in(db, addresses)? {
                selected.push(Saved {
                    book,
                    id,
                    name,
                    addresses,
                });
            }
        }
        let mut cards = Vec::new();
        for card in selected {
            let mut shared = Vec::new();
            let mut own = Vec::new();
            for address in &card.addresses {
                let mut elsewhere = false;
                for (book, db) in books.iter().enumerate() {
                    elsewhere |=
                        shared_in(db, &card, address, (card.book == book).then_some(card.id))?;
                }
                if !elsewhere {
                    own.push(address.clone());
                } else if addresses.iter().any(|asked| same_address(asked, address)) {
                    shared.push(address.clone());
                }
            }
            cards.push(Card {
                name: card.name,
                whose: whose.map(str::to_string),
                addresses: own,
                shared,
            });
        }
        Ok(cards)
    };
    read().map_err(|e| format!("can't read this Mac's contacts: {e}"))
}

/// The Contacts databases: one for each account, and the one for cards kept only on this Mac.
fn books(home: &Path) -> Result<Vec<PathBuf>, String> {
    let folder = home.join("Library/Application Support/AddressBook");
    let accounts = std::fs::read_dir(folder.join("Sources"));
    let accounts = match accounts {
        Ok(found) => found.flatten().map(|e| e.path()).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(format!("can't read this Mac's contacts: {e}")),
    };
    let folders = accounts.into_iter().chain([folder]);
    let mut books: Vec<_> = folders.map(|f| f.join("AddressBook-v22.abcddb")).collect();
    books.retain(|book| book.exists());
    if books.is_empty() {
        return Err("this Mac has no contacts".into());
    }
    Ok(books)
}

fn open(book: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(book, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    db.create_scalar_function("contact_address", 1, flags, |ctx| {
        Ok(ctx
            .get::<Option<String>>(0)?
            .and_then(|a| reachable_address(&a)))
    })?;
    db.create_scalar_function("contact_name", 4, flags, |ctx| {
        let text = |i| -> rusqlite::Result<String> {
            Ok(ctx
                .get::<Option<String>>(i)?
                .unwrap_or_default()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "))
        };
        let full = format!("{} {}", text(0)?, text(1)?).trim().to_string();
        Ok([full, text(2)?, text(3)?]
            .into_iter()
            .find(|n| !n.is_empty())
            .unwrap_or_default())
    })?;
    Ok(db)
}

/// Only matching cards' names and details leave SQLite, not the rest of the address book.
fn cards_in(
    db: &Connection,
    addresses: &[String],
) -> rusqlite::Result<Vec<(i64, String, Vec<String>)>> {
    let addresses: Vec<_> = addresses
        .iter()
        .filter_map(|a| reachable_address(a))
        .collect();
    let mut rows = db.prepare(
        "WITH addresses AS (
             SELECT ZOWNER AS owner, ZFULLNUMBER AS address FROM ZABCDPHONENUMBER
             UNION ALL SELECT ZOWNER, ZADDRESS FROM ZABCDEMAILADDRESS
         )
         SELECT r.Z_PK, contact_name(r.ZFIRSTNAME, r.ZLASTNAME, r.ZNICKNAME, r.ZORGANIZATION),
                contact_address(a.address)
         FROM ZABCDRECORD r JOIN addresses a ON a.owner = r.Z_PK
         WHERE r.Z_PK IN (
             SELECT owner FROM addresses
             WHERE contact_address(address) IN (SELECT value FROM json_each(?1))
         ) AND contact_address(a.address) IS NOT NULL ORDER BY r.Z_PK",
    )?;
    let mut rows = rows.query([json!(addresses).to_string()])?;
    let mut cards: Vec<(i64, String, Vec<String>)> = Vec::new();
    while let Some(row) = rows.next()? {
        let name = row.get(1)?;
        let address = row.get(2)?;
        let id = row.get(0)?;
        match cards.last_mut() {
            Some(card) if card.0 == id => card.2.push(address),
            _ => cards.push((id, name, vec![address])),
        }
    }
    Ok(cards)
}

/// Check competing ownership without returning another person's name or card details.
fn shared_in(
    db: &Connection,
    card: &Saved,
    address: &str,
    own_id: Option<i64>,
) -> rusqlite::Result<bool> {
    let mut addresses = card.addresses.clone();
    addresses.sort();
    addresses.dedup();
    db.query_row(
        "WITH addresses AS (
             SELECT ZOWNER AS owner, ZFULLNUMBER AS address FROM ZABCDPHONENUMBER
             UNION ALL SELECT ZOWNER, ZADDRESS FROM ZABCDEMAILADDRESS
         )
         SELECT EXISTS(
             SELECT 1 FROM ZABCDRECORD r
             WHERE r.Z_PK IN (SELECT owner FROM addresses WHERE contact_address(address) = ?1)
               AND (?2 IS NULL OR r.Z_PK != ?2)
               AND (?3 = '' OR
                    contact_name(r.ZFIRSTNAME, r.ZLASTNAME, r.ZNICKNAME, r.ZORGANIZATION) != ?3 COLLATE NOCASE
                    OR EXISTS(SELECT 1 FROM addresses a WHERE a.owner = r.Z_PK
                        AND contact_address(a.address) IS NOT NULL
                        AND contact_address(a.address) NOT IN (SELECT value FROM json_each(?4)))
                    OR (SELECT count(DISTINCT contact_address(a.address)) FROM addresses a
                        WHERE a.owner = r.Z_PK) != json_array_length(?4))
         )",
        params![address, own_id, card.name, json!(addresses).to_string()],
        |row| row.get(0),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A made-up account's contacts: each person's first name and what is on their card.
    fn account(home: &Path, at: &str, people: &[(&str, &[&str])]) {
        let folder = home
            .join("Library/Application Support/AddressBook")
            .join(at);
        std::fs::create_dir_all(&folder).unwrap();
        let db = Connection::open(folder.join("AddressBook-v22.abcddb")).unwrap();
        db.execute_batch(
            "CREATE TABLE ZABCDRECORD (Z_PK INTEGER PRIMARY KEY, ZFIRSTNAME TEXT, ZLASTNAME TEXT,
                 ZNICKNAME TEXT, ZORGANIZATION TEXT);
             CREATE TABLE ZABCDPHONENUMBER (ZOWNER INTEGER, ZFULLNUMBER TEXT);
             CREATE TABLE ZABCDEMAILADDRESS (ZOWNER INTEGER, ZADDRESS TEXT);",
        )
        .unwrap();
        for (id, (name, addresses)) in (1i64..).zip(people) {
            db.execute(
                "INSERT INTO ZABCDRECORD (Z_PK, ZFIRSTNAME) VALUES (?1, ?2)",
                (id, name),
            )
            .unwrap();
            for address in *addresses {
                let into = match address.contains('@') {
                    true => "INSERT INTO ZABCDEMAILADDRESS VALUES (?1, ?2)",
                    false => "INSERT INTO ZABCDPHONENUMBER VALUES (?1, ?2)",
                };
                db.execute(into, (id, address)).unwrap();
            }
        }
    }

    fn found(home: &Path, address: &str) -> Vec<(String, Vec<String>)> {
        let cards = read(home, &[address.into()], Some("Pat")).unwrap();
        cards.into_iter().map(|c| (c.name, c.addresses)).collect()
    }

    #[test]
    fn only_the_cards_asked_for_are_read_and_a_shared_address_names_nobody() {
        let home = tempfile::tempdir().unwrap();
        let landline = "(555) 010-0009";
        account(
            home.path(),
            "Sources/one",
            &[
                (
                    "Kit\nRivera",
                    &["(555) 010-0001", "Kit@Example.test", landline],
                ),
                ("Lee", &["+1 555 010 0002", landline]),
            ],
        );
        account(home.path(), "", &[("Sam", &["+15550100003"])]);

        let kit = ("Kit Rivera", vec!["+15550100001", "kit@example.test"]);
        let own = |(name, addresses): (&str, Vec<&str>)| {
            let addresses = addresses.into_iter().map(String::from).collect();
            (name.to_string(), addresses)
        };
        assert_eq!(found(home.path(), "+15550100001"), [own(kit)]);
        assert_eq!(
            found(home.path(), "+15550100003"),
            [own(("Sam", vec!["+15550100003"]))]
        );
        assert_eq!(found(home.path(), "+15550100004"), []);
        let names: Vec<_> = found(home.path(), "+15550100009")
            .into_iter()
            .map(|c| c.0)
            .collect();
        assert_eq!(names, ["Kit Rivera", "Lee"]);
    }

    #[test]
    fn an_address_two_people_share_is_nobodys_even_when_both_are_in_the_chat() {
        let (dad, lee, family) = ("+15550100001", "+15550100002", "home@example.test");
        for lee_is in ["Lee", "Dad"] {
            let home = tempfile::tempdir().unwrap();
            let people: &[(&str, &[&str])] = &[("Dad", &[dad, family]), (lee_is, &[lee, family])];
            account(home.path(), "Sources/one", people);
            let cards = read(home.path(), &[family.into(), lee.into()], None).unwrap();
            let cards: Vec<_> = cards.into_iter().map(|c| (c.addresses, c.shared)).collect();
            let only = |a: &str| vec![a.to_string()];
            assert_eq!(
                cards,
                [(only(dad), only(family)), (only(lee), only(family))]
            );
        }
    }

    #[test]
    fn a_father_and_son_of_one_name_in_two_accounts_are_two_people() {
        let (phone, family) = ("+15550100001", "home@example.test");
        let home = tempfile::tempdir().unwrap();
        account(home.path(), "Sources/one", &[("John Smith", &[family])]);
        account(
            home.path(),
            "Sources/two",
            &[("John Smith", &[phone, family])],
        );
        let cards = read(home.path(), &[phone.into()], None).unwrap();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].addresses, [phone]);
    }

    #[test]
    fn a_card_kept_in_two_accounts_is_one_person() {
        let home = tempfile::tempdir().unwrap();
        let both: &[&str] = &["+15550100001", "kit@example.test"];
        account(home.path(), "Sources/one", &[("Kit", both)]);
        account(home.path(), "Sources/two", &[("Kit", both)]);
        let cards = read(home.path(), &["+15550100001".into()], None).unwrap();
        assert_eq!(cards.len(), 2);
        assert!(cards.iter().all(|c| c.shared.is_empty()));
    }

    #[test]
    fn an_unnamed_card_still_makes_an_address_shared() {
        let home = tempfile::tempdir().unwrap();
        let (phone, email) = ("+15550100001", "kit@example.test");
        account(
            home.path(),
            "Sources/one",
            &[("Kit", &[phone, email]), ("", &[phone])],
        );
        let cards = read(home.path(), &[phone.into()], None).unwrap();
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].addresses, [email]);
        assert_eq!(cards[0].shared, [phone]);
        assert!(cards[1].name.is_empty());
        assert!(cards[1].addresses.is_empty());
        assert_eq!(cards[1].shared, [phone]);
    }

    #[test]
    fn an_unnamed_unique_card_keeps_its_addresses() {
        let home = tempfile::tempdir().unwrap();
        let (phone, email) = ("+15550100001", "kit@example.test");
        account(home.path(), "Sources/one", &[("", &[phone, email])]);
        let cards = read(home.path(), &[phone.into()], Some("Pat")).unwrap();
        assert_eq!(cards.len(), 1);
        assert!(cards[0].name.is_empty());
        assert_eq!(cards[0].addresses, [phone, email]);
        assert!(cards[0].shared.is_empty());
    }

    #[test]
    fn unrelated_card_details_are_not_loaded() {
        let home = tempfile::tempdir().unwrap();
        let phone = "+15550100001";
        account(
            home.path(),
            "Sources/one",
            &[("Kit", &[phone]), ("Unrelated", &["+15550100002"])],
        );
        let path = home
            .path()
            .join("Library/Application Support/AddressBook/Sources/one/AddressBook-v22.abcddb");
        // Loading this unrelated name as text would fail.
        Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE ZABCDRECORD SET ZFIRSTNAME = X'80' WHERE Z_PK = 2",
                [],
            )
            .unwrap();
        let db = open(&path).unwrap();
        let cards = cards_in(&db, &[phone.into()]).unwrap();
        assert_eq!(cards, [(1, "Kit".into(), vec![phone.into()])]);
        assert_eq!(
            found(home.path(), phone),
            [("Kit".into(), vec![phone.into()])]
        );
    }

    #[test]
    fn contacts_missing_or_not_a_database_are_an_error() {
        let home = tempfile::tempdir().unwrap();
        assert!(read(home.path(), &["+15550100001".into()], None).is_err());
        account(home.path(), "Sources/one", &[("Kit", &["+15550100001"])]);
        let folder = home.path().join("Library/Application Support/AddressBook");
        std::fs::write(
            folder.join("AddressBook-v22.abcddb"),
            "not a database, but long enough",
        )
        .unwrap();
        assert!(read(home.path(), &["+15550100001".into()], None).is_err());
    }
}
