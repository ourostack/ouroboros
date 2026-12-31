//! Who the people in an iMessage chat are in the family member's contacts.
//!
//! A person writes from a number no friend record has, while their contact card also holds the
//! email a record does have. [`SavedContacts`] is the host's friend directory with those cards
//! read in, so every lookup of an address finds the same person. Only the address counts: a saved
//! name is shown to the agent and raises nobody's trust. When a card fits more than one record,
//! nobody is matched and the agent is told of both.

use crate::friends::{
    ExternalId, FriendDirectory, FriendRecord, SavedAs, reachable_address, same_address,
};
use crate::link::lock;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long what the contacts say of an address is used before they are read again.
/// 1 h: Claude 12-27, a card changes rarely and a read can cross machines; a guess
const READ_AGAIN: u64 = 3_600_000;
/// The same after a read that failed: the other Mac may only just have woken.
/// 1 min: Claude 12-28, soon enough for a person's next message; a guess
const TRY_AGAIN: u64 = 60_000;
/// How long a message waits for such a second read, as the rest of its chat waits with it.
/// 15 s: Claude 12-28, the other Mac asks for work every 10 s; a guess
const FOR_ANOTHER_TRY: Duration = Duration::from_secs(15);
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
    /// Those asked for that someone else's card has too, which say nothing of who has them.
    #[serde(default)]
    pub shared: Vec<String>,
}

impl Card {
    fn has(&self, address: &str) -> bool {
        let mut all = self.addresses.iter().chain(&self.shared);
        all.any(|a| same_address(a, address))
    }
}

/// Where cards come from, and where a person's addresses are kept.
pub trait Contacts: Send + Sync {
    /// The cards that hold any of `addresses`.
    fn cards(&self, addresses: &[String]) -> Result<Vec<Card>, String>;
    /// Adds `address` to the friend record `friend_id`, reporting and returning any failure.
    fn link(&self, friend_id: &str, address: &str) -> Result<(), String>;
}

#[derive(Default)]
struct Looked {
    /// When to read again.
    due_ms: u64,
    reading: bool,
    /// Whether a message has waited its full time and got nothing.
    waited: bool,
    /// Why the last read failed, when it did.
    failed: Option<String>,
    cards: Vec<Card>,
}

struct Source {
    contacts: Arc<dyn Contacts>,
    patience: Duration,
}

enum LinkState {
    Pending,
    Saved(String),
    RetryAt(u64),
}

/// The friend directory, which also knows people by the other addresses on their contact card.
#[derive(Clone)]
pub struct SavedContacts {
    friends: Arc<dyn FriendDirectory>,
    source: Arc<OnceLock<Source>>,
    /// What the contacts said, by address.
    looked: Arc<(Mutex<HashMap<String, Looked>>, Condvar)>,
    /// The addresses already asked to be saved, regardless of which record they fit.
    linked: Arc<Mutex<HashMap<String, LinkState>>>,
}

impl SavedContacts {
    pub fn new(friends: Arc<dyn FriendDirectory>) -> Self {
        Self {
            friends,
            source: Arc::default(),
            looked: Arc::default(),
            linked: Arc::default(),
        }
    }

    /// Reads cards from `contacts`. A message nobody can be found for waits `patience` for them.
    pub fn read_from(&self, contacts: Arc<dyn Contacts>, patience: Duration) {
        let _ = self.source.set(Source { contacts, patience });
    }

    /// Reads the cards of the people in a chat, `sender` among them, and saves the addresses of
    /// those who are friends. Without an answer in time, everyone stays who they were, and for a
    /// sender nobody knows, or who is known only from a group, this returns why the cards couldn't
    /// tell.
    pub fn look_up(&self, sender: &str, others: &[String], now_ms: u64) -> Option<String> {
        let source = self.source.get()?;
        let mut people = vec![sender.to_string()];
        people.extend(others.iter().filter(|o| *o != sender).cloned());
        let known = |person: &String| {
            let record = self.friends.lookup("imessage", person);
            record.is_some_and(|friend| !friend.only_from_a_group())
        };
        // In a group the rest of the chat would wait with them, so a record from one is enough there.
        let is_known = match self.friends.lookup("imessage", sender) {
            Some(friend) => people.len() > 1 || !friend.only_from_a_group(),
            None => false,
        };
        let (unread, waited) = {
            let mut looked = lock(&self.looked.0);
            let due = |p: &&String| {
                looked
                    .get(*p)
                    .is_none_or(|l| !l.reading && now_ms >= l.due_ms)
            };
            let unread: Vec<String> = people.iter().filter(due).cloned().collect();
            for person in &unread {
                let entry = looked.entry(person.clone()).or_default();
                (entry.due_ms, entry.reading) = (now_ms + READ_AGAIN, true);
            }
            let entry = looked.entry(sender.to_string()).or_default();
            let waited = entry.waited;
            entry.waited |= entry.reading && !is_known;
            (unread, waited)
        };
        let asks = !unread.is_empty();
        if asks {
            let (contacts, book) = (Arc::clone(&source.contacts), Arc::clone(&self.looked));
            let directory = self.clone();
            std::thread::spawn(move || {
                let said = ouro_core::panics::catch(|| contacts.cards(&unread));
                let mut looked = lock(&book.0);
                for person in &unread {
                    let entry = looked.entry(person.clone()).or_default();
                    entry.reading = false;
                    entry.failed = match &said {
                        Ok(Ok(_)) => None,
                        // No family member's contacts are kept anywhere, which is an answer.
                        Ok(Err(why)) => (!why.is_empty()).then(|| why.clone()),
                        Err(_) => Some("reading the contacts crashed".into()),
                    };
                    if let Ok(Ok(cards)) = &said {
                        entry.cards = cards.iter().filter(|c| c.has(person)).cloned().collect();
                        entry.waited = false;
                    } else {
                        entry.due_ms = now_ms + TRY_AGAIN;
                    }
                }
                drop(looked);
                book.1.notify_all();
                if matches!(said, Ok(Ok(_))) {
                    directory.save_addresses(&unread, now_ms);
                }
            });
        }
        // Cards add nothing to a chat of people the records already name, so it doesn't wait.
        // Nor does it wait at length twice for contacts that don't answer: whoever else is in the
        // chat waits too.
        if !is_known {
            let patience = match waited {
                false => source.patience,
                true if asks => FOR_ANOTHER_TRY,
                true => FOR_NAMES,
            };
            self.wait_for(&people[..1], patience);
        }
        if asks && !people.iter().all(known) {
            self.wait_for(&people, FOR_NAMES);
        }
        if !asks {
            self.save_later(people, now_ms);
        }
        let found = self.lookup("imessage", sender);
        if found.is_some_and(|friend| !friend.only_from_a_group()) {
            return None;
        }
        let looked = lock(&self.looked.0);
        let last = looked.get(sender)?;
        match last.reading {
            true => Some("the contacts haven't answered yet".into()),
            false => last.failed.clone(),
        }
    }

    pub(crate) fn save_later(&self, people: Vec<String>, now_ms: u64) {
        let directory = self.clone();
        std::thread::spawn(move || directory.save_addresses(&people, now_ms));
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

    /// Gives each friend's one record every address on their card, but for a number that was shut
    /// out as a caller. A record that was shut out gets none.
    fn save_addresses(&self, people: &[String], now_ms: u64) {
        let Some(source) = self.source.get() else {
            return;
        };
        let cards: Vec<_> = people
            .iter()
            .map(|person| (person, self.cards_of(person)))
            .filter(|(_, cards)| !cards.is_empty())
            .collect();
        if cards.is_empty() {
            return;
        }
        let records = self.friends.records();
        let mut missing = Vec::new();
        for (person, cards) in cards {
            let fits = Self::matching_records(&records, person, &cards);
            let ([friend], true) = (&fits[..], one_person(&cards, person)) else {
                continue;
            };
            if friend.revoked() {
                continue;
            }
            let addresses = cards.iter().flat_map(|c| &c.addresses);
            for address in addresses {
                if records.iter().any(|f| shut_out_as_caller(f, address)) {
                    continue;
                }
                let ids = &friend.external_ids;
                if !ids.iter().any(|id| id.matches("imessage", address, None)) {
                    let key = reachable_address(address)
                        .unwrap_or_else(|| address.trim().to_ascii_lowercase());
                    let mut linked = lock(&self.linked);
                    let due = match linked.get(&key) {
                        None => true,
                        Some(LinkState::RetryAt(due)) => now_ms >= *due,
                        Some(LinkState::Saved(id)) => id != &friend.id,
                        Some(LinkState::Pending) => false,
                    };
                    if due {
                        linked.insert(key.clone(), LinkState::Pending);
                        missing.push((friend.id.clone(), address.clone(), key));
                    }
                }
            }
        }
        if !missing.is_empty() {
            let contacts = Arc::clone(&source.contacts);
            let linked = Arc::clone(&self.linked);
            std::thread::spawn(move || {
                for (friend, address, key) in missing {
                    let state = match contacts.link(&friend, &address) {
                        Ok(()) => LinkState::Saved(friend),
                        Err(_) => LinkState::RetryAt(now_ms.saturating_add(TRY_AGAIN)),
                    };
                    lock(&linked).insert(key, state);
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

    /// Every record with `address` or another address on its `cards`, but for those that say no
    /// more than that someone was in a group.
    fn fits(&self, address: &str, cards: &[Card]) -> Vec<FriendRecord> {
        Self::matching_records(&self.friends.records(), address, cards)
    }

    fn matching_records(
        records: &[FriendRecord],
        address: &str,
        cards: &[Card],
    ) -> Vec<FriendRecord> {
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
        records
            .iter()
            .filter(|f| !f.only_from_a_group() && (has(f) || on_card(f)))
            .cloned()
            .collect()
    }
}

/// Whether `record` was shut out and has `address` as a number it calls from.
fn shut_out_as_caller(record: &FriendRecord, address: &str) -> bool {
    let calls_from = |id: &ExternalId| {
        ["voice", "voice_pstn", "pstn", "phone"].contains(&id.provider.as_str())
            && same_address(&id.external_id, address)
    };
    record.revoked() && record.external_ids.iter().any(calls_from)
}

/// Whether `cards` are all of one person, who alone has `address`.
fn one_person(cards: &[Card], address: &str) -> bool {
    let shared = |c: &Card| c.shared.iter().any(|a| same_address(a, address));
    let named_alike = |two: &[Card]| two[0].name.eq_ignore_ascii_case(&two[1].name);
    !cards.iter().any(shared) && cards.windows(2).all(named_alike)
}

impl FriendDirectory for SavedContacts {
    fn lookup_in_tenant(
        &self,
        transport: &str,
        external_id: &str,
        tenant: Option<&str>,
    ) -> Option<FriendRecord> {
        // Whoever was shut out by this number as a caller is shut out here too, though a friend's
        // record or card has it.
        if transport == "imessage" {
            let mut records = self.friends.records().into_iter();
            if let Some(out) = records.find(|f| shut_out_as_caller(f, external_id)) {
                return Some(out);
            }
        }
        let known = self
            .friends
            .lookup_in_tenant(transport, external_id, tenant);
        // A record made from a group's list has their number, and their card may say who they are.
        let says_who = known.as_ref().is_some_and(|f| !f.only_from_a_group());
        if says_who || transport != "imessage" {
            return known;
        }
        let cards = self.cards_of(external_id);
        if cards.is_empty() || !one_person(&cards, external_id) {
            return known;
        }
        let mut fits = self.fits(external_id, &cards);
        match fits.len() {
            1 => Some(fits.remove(0)),
            _ => known,
        }
    }

    fn saved_as(&self, transport: &str, external_id: &str) -> Option<SavedAs> {
        let cards = self.cards_of(external_id);
        let first = cards.first().filter(|_| transport == "imessage")?;
        let mut names: Vec<&str> = Vec::new();
        for card in &cards {
            if !card.name.is_empty() && !names.iter().any(|n| n.eq_ignore_ascii_case(&card.name)) {
                names.push(&card.name);
            }
        }
        let whose = first.whose.as_deref().unwrap_or("the family member");
        let name = match names.is_empty() {
            true => String::new(),
            false => format!("saved as {} in {whose}'s contacts", names.join(" and as ")),
        };
        let fits = self.fits(external_id, &cards);
        let unsure = (fits.len() > 1 && one_person(&cards, external_id)).then(|| {
            let ids = fits
                .iter()
                .map(|f| format!("{} (friend_id: {})", f.name, f.id));
            format!(
                "that card fits more than one friend record, {}, so nothing was merged",
                ids.collect::<Vec<_>>().join(" and ")
            )
        });
        (!name.is_empty() || unsure.is_some()).then_some(SavedAs { name, unsure })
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
