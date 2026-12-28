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
use rusqlite::{Connection, OpenFlags};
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

    fn link(&self, friend_id: &str, address: &str) {
        let Some(daemon) = self.0.upgrade() else {
            return;
        };
        let args = json!({
            "friendId": friend_id,
            "provider": "imessage-handle",
            "externalId": address,
        });
        // Without a friends server the card still says who they are, each time.
        let tools = daemon.mcp_tools();
        if let Some(Err(why)) = tools.call(FRIENDS_SERVER, "link_identity", args) {
            log(&daemon, "address_not_saved", &why);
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
    name: String,
    addresses: Vec<String>,
}

impl Saved {
    fn has(&self, address: &str) -> bool {
        self.addresses.iter().any(|a| same_address(a, address))
    }

    /// Whether `other` is this card again, as a second account keeps it: the same name and the
    /// same addresses. A father and son can share a name and an email, so less than that isn't.
    fn is_copy_of(&self, other: &Self) -> bool {
        let within = |a: &Self, b: &Self| a.addresses.iter().all(|address| b.has(address));
        self.name.eq_ignore_ascii_case(&other.name) && within(self, other) && within(other, self)
    }
}

/// The cards in `home`'s contacts with any of `addresses`, each with the addresses that nobody
/// else's card has: a landline two people share says nothing of which one it is.
fn read(home: &Path, addresses: &[String], whose: Option<&str>) -> Result<Vec<Card>, String> {
    let mut all = Vec::new();
    let mut failed = None;
    let books = books(home)?;
    for book in &books {
        match cards_in(book) {
            Ok(cards) => all.extend(
                cards
                    .into_iter()
                    .map(|(name, addresses)| Saved { name, addresses }),
            ),
            // A card in an unread account could be a second person with the same address.
            Err(e) => failed = Some(format!("can't read this Mac's contacts: {e}")),
        }
    }
    if let Some(why) = failed {
        return Err(why);
    }
    let asked = |card: &&Saved| addresses.iter().any(|a| card.has(a));
    let cards = all.iter().filter(asked).map(|card| {
        let elses = |a: &String| all.iter().any(|c| c.has(a) && !c.is_copy_of(card));
        let (mut shared, own): (Vec<String>, _) = card.addresses.iter().cloned().partition(elses);
        // The host is told of a shared address only when it asked for it.
        shared.retain(|a| addresses.iter().any(|asked| same_address(asked, a)));
        Card {
            name: card.name.clone(),
            whose: whose.map(str::to_string),
            addresses: own,
            shared,
        }
    });
    Ok(cards.collect())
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

/// Every named card in one database, with its addresses as iMessage writes them.
fn cards_in(book: &Path) -> rusqlite::Result<Vec<(String, Vec<String>)>> {
    let db = Connection::open_with_flags(book, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut rows = db.prepare(
        "SELECT r.Z_PK, r.ZFIRSTNAME, r.ZLASTNAME, r.ZNICKNAME, r.ZORGANIZATION, a.address
         FROM ZABCDRECORD r JOIN (
             SELECT ZOWNER AS owner, ZFULLNUMBER AS address FROM ZABCDPHONENUMBER
             UNION ALL SELECT ZOWNER, ZADDRESS FROM ZABCDEMAILADDRESS
         ) a ON a.owner = r.Z_PK
         WHERE a.address IS NOT NULL ORDER BY r.Z_PK",
    )?;
    let mut rows = rows.query([])?;
    let mut cards: Vec<(i64, String, Vec<String>)> = Vec::new();
    while let Some(row) = rows.next()? {
        let text = |i: usize| -> rusqlite::Result<String> {
            let text: Option<String> = row.get(i)?;
            // One line, however it was saved.
            Ok(text
                .unwrap_or_default()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "))
        };
        let full = format!("{} {}", text(1)?, text(2)?).trim().to_string();
        let names = [full, text(3)?, text(4)?];
        let Some(name) = names.into_iter().find(|n| !n.is_empty()) else {
            continue;
        };
        let Some(address) = reachable_address(&text(5)?) else {
            continue;
        };
        let id = row.get(0)?;
        match cards.last_mut() {
            Some(card) if card.0 == id => card.2.push(address),
            _ => cards.push((id, name, vec![address])),
        }
    }
    Ok(cards.into_iter().map(|c| (c.1, c.2)).collect())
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
