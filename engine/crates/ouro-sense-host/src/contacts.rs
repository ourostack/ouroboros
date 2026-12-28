//! Who the people in an iMessage chat are in the family member's contacts.
//!
//! A person writes from a number no friend record has, while their contact card also holds the
//! email a record does have. [`SavedContacts`] is the host's friend directory with those cards
//! read in, so every lookup of an address finds the same person. Only the address counts: a saved
//! name is shown to the agent and raises nobody's trust. When a card fits more than one record,
//! nobody is matched and the agent is told of both.

use crate::friends::{FriendDirectory, FriendRecord, SavedAs, same_address};
use crate::link::lock;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long what the contacts say of an address is used before they are read again.
/// 1 h: Claude 12-27, a card changes rarely and a read can cross machines; a guess
const READ_AGAIN: u64 = 3_600_000;
/// How long a turn that starts anyway waits for the cards, which only add names to it.
/// 2 s: Claude 12-27, enough for a read on this Mac, not for one on another; a guess
const FOR_NAMES: Duration = Duration::from_secs(2);

/// One contact card.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Card {
    pub name: String,
    /// Whose contacts it is in, when that is known.
    #[serde(default)]
    pub whose: Option<String>,
    /// The numbers and emails on it that no card of someone else has, written as iMessage does.
    pub addresses: Vec<String>,
}

impl Card {
    fn has(&self, address: &str) -> bool {
        self.addresses.iter().any(|a| same_address(a, address))
    }
}

/// Where cards come from, and where a person's addresses are kept.
pub trait Contacts: Send + Sync {
    /// The cards that hold any of `addresses`.
    fn cards(&self, addresses: &[String]) -> Result<Vec<Card>, String>;
    /// Adds `address` to the friend record `friend_id`.
    fn link(&self, friend_id: &str, address: &str);
}

#[derive(Default)]
struct Looked {
    at_ms: u64,
    reading: bool,
    cards: Vec<Card>,
}

struct Source {
    contacts: Arc<dyn Contacts>,
    patience: Duration,
}

/// The friend directory, which also knows people by the other addresses on their contact card.
pub struct SavedContacts {
    friends: Arc<dyn FriendDirectory>,
    source: OnceLock<Source>,
    /// What the contacts said, by address.
    looked: Arc<(Mutex<HashMap<String, Looked>>, Condvar)>,
    /// The `(friend id, address)` pairs already asked to be saved.
    linked: Mutex<HashSet<(String, String)>>,
}

impl SavedContacts {
    pub fn new(friends: Arc<dyn FriendDirectory>) -> Self {
        Self {
            friends,
            source: OnceLock::new(),
            looked: Arc::default(),
            linked: Mutex::default(),
        }
    }

    /// Reads cards from `contacts`. A message nobody can be found for waits `patience` for them.
    pub fn read_from(&self, contacts: Arc<dyn Contacts>, patience: Duration) {
        let _ = self.source.set(Source { contacts, patience });
    }

    /// Reads the cards of the people in a chat, `sender` among them, and saves the addresses of
    /// those who are friends. Without an answer in time, everyone stays who they were.
    pub fn look_up(&self, sender: &str, others: &[String], now_ms: u64) {
        let Some(source) = self.source.get() else {
            return;
        };
        let mut people = vec![sender.to_string()];
        people.extend(others.iter().filter(|o| *o != sender).cloned());
        let unread: Vec<String> = {
            let mut looked = lock(&self.looked.0);
            let due = |p: &&String| {
                looked
                    .get(*p)
                    .is_none_or(|l| !l.reading && now_ms.saturating_sub(l.at_ms) >= READ_AGAIN)
            };
            let unread: Vec<String> = people.iter().filter(due).cloned().collect();
            for person in &unread {
                let entry = looked.entry(person.clone()).or_default();
                (entry.at_ms, entry.reading) = (now_ms, true);
            }
            unread
        };
        let known = |person: &String| self.friends.lookup("imessage", person).is_some();
        let is_known = self.friends.lookup("imessage", sender).is_some();
        let asks = !unread.is_empty();
        if asks {
            let (contacts, book) = (Arc::clone(&source.contacts), Arc::clone(&self.looked));
            std::thread::spawn(move || {
                let said = ouro_core::panics::catch(|| contacts.cards(&unread));
                let mut looked = lock(&book.0);
                for person in &unread {
                    let entry = looked.entry(person.clone()).or_default();
                    entry.reading = false;
                    if let Ok(Ok(cards)) = &said {
                        entry.cards = cards.iter().filter(|c| c.has(person)).cloned().collect();
                    }
                }
                book.1.notify_all();
            });
        }
        // Cards add nothing to a chat of people the records already name, so it doesn't wait.
        if !is_known || (asks && !people.iter().all(known)) {
            let patience = if is_known { FOR_NAMES } else { source.patience };
            self.wait_for(&people, patience);
        }
        self.save_addresses(source, &people);
    }

    fn wait_for(&self, people: &[String], patience: Duration) {
        let until = Instant::now() + patience;
        let mut looked = lock(&self.looked.0);
        while people
            .iter()
            .any(|p| looked.get(p).is_some_and(|l| l.reading))
        {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            looked = self
                .looked
                .1
                .wait_timeout(looked, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    /// Gives each friend's one record every address on their card. A record that was shut out
    /// gets none.
    fn save_addresses(&self, source: &Source, people: &[String]) {
        let mut missing = Vec::new();
        for person in people {
            let cards = self.cards_of(person);
            let fits = self.fits(person, &cards);
            let ([friend], false) = (&fits[..], differ(&cards)) else {
                continue;
            };
            if friend.revoked() {
                continue;
            }
            let addresses = cards.iter().flat_map(|c| &c.addresses);
            for address in addresses {
                let ids = &friend.external_ids;
                let pair = (friend.id.clone(), address.clone());
                if !ids.iter().any(|id| id.matches("imessage", &pair.1, None))
                    && lock(&self.linked).insert(pair.clone())
                {
                    missing.push(pair);
                }
            }
        }
        if !missing.is_empty() {
            let contacts = Arc::clone(&source.contacts);
            std::thread::spawn(move || {
                for (friend, address) in missing {
                    contacts.link(&friend, &address);
                }
            });
        }
    }

    fn cards_of(&self, address: &str) -> Vec<Card> {
        let looked = lock(&self.looked.0);
        looked
            .get(address)
            .map(|l| l.cards.clone())
            .unwrap_or_default()
    }

    /// Every record with `address` or another address on its `cards`.
    fn fits(&self, address: &str, cards: &[Card]) -> Vec<FriendRecord> {
        let on_card = |friend: &FriendRecord| {
            let mut addresses = cards.iter().flat_map(|c| &c.addresses);
            addresses.any(|a| {
                let has = |sense| {
                    friend
                        .external_ids
                        .iter()
                        .any(|id| id.matches(sense, a, None))
                };
                has("imessage") || has("mail")
            })
        };
        let has = |f: &FriendRecord| {
            let mut ids = f.external_ids.iter();
            ids.any(|id| id.matches("imessage", address, None))
        };
        let mut records = self.friends.records();
        records.retain(|f| has(f) || on_card(f));
        records
    }
}

/// Whether `cards` are of different people, so none says who has the address they share.
fn differ(cards: &[Card]) -> bool {
    cards
        .windows(2)
        .any(|two| !two[0].name.eq_ignore_ascii_case(&two[1].name))
}

impl FriendDirectory for SavedContacts {
    fn lookup_in_tenant(
        &self,
        transport: &str,
        external_id: &str,
        tenant: Option<&str>,
    ) -> Option<FriendRecord> {
        let known = self
            .friends
            .lookup_in_tenant(transport, external_id, tenant);
        if known.is_some() || transport != "imessage" {
            return known;
        }
        let mut fits = self.matching_in_tenant(transport, external_id, tenant);
        (fits.len() == 1).then(|| fits.remove(0))
    }

    fn matching_in_tenant(
        &self,
        transport: &str,
        external_id: &str,
        tenant: Option<&str>,
    ) -> Vec<FriendRecord> {
        let matching = self
            .friends
            .matching_in_tenant(transport, external_id, tenant);
        if !matching.is_empty() || transport != "imessage" {
            return matching;
        }
        let cards = self.cards_of(external_id);
        if cards.is_empty() || differ(&cards) {
            return Vec::new();
        }
        self.fits(external_id, &cards)
    }

    fn saved_as(&self, transport: &str, external_id: &str) -> Option<SavedAs> {
        let cards = self.cards_of(external_id);
        let first = cards.first().filter(|_| transport == "imessage")?;
        let mut names: Vec<&str> = Vec::new();
        for card in &cards {
            if !names.iter().any(|n| n.eq_ignore_ascii_case(&card.name)) {
                names.push(&card.name);
            }
        }
        let whose = first.whose.as_deref().unwrap_or("the family member");
        let name = format!("saved as {} in {whose}'s contacts", names.join(" and as "));
        let fits = self.fits(external_id, &cards);
        let unsure = (fits.len() > 1 && names.len() == 1).then(|| {
            let ids = fits
                .iter()
                .map(|f| format!("{} (friend_id: {})", f.name, f.id));
            format!(
                "that card fits more than one friend record, {}, so nothing was merged",
                ids.collect::<Vec<_>>().join(" and ")
            )
        });
        Some(SavedAs { name, unsure })
    }

    fn current_did(&self, external_id: &str) -> Option<String> {
        self.friends.current_did(external_id)
    }

    fn past_dids(&self, external_id: &str) -> Vec<String> {
        self.friends.past_dids(external_id)
    }

    fn records(&self) -> Vec<FriendRecord> {
        self.friends.records()
    }

    fn owner(&self) -> Option<FriendRecord> {
        self.friends.owner()
    }
}
