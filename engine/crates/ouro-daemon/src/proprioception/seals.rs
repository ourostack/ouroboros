//! The places nothing leaves: which chats `sealed` in `agent.json` puts in one, and what that
//! keeps out of every other chat, at every trust level and for other agents too.
//!
//! The owner's own chat is outside them as well. Words nobody can place could be from a sealed
//! one, so on an agent that has any they are shown only to the owner alone, and said to be so.

use super::shown::{chat_behind, plain, writes_to};
use crate::sense_bridge::transport_in;
use ouro_arc::ArcStore;
use ouro_mind::sealed::{Entry, Sealed};
use serde_json::Value;
use std::io::ErrorKind;
use std::path::Path;

/// Where a chat is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Where {
    Sealed(String),
    Open,
    /// It could be in a sealed place, and nothing says.
    Unknown,
}

/// What `agent.json` seals, when it seals anything.
#[derive(Debug, Clone)]
pub(crate) struct Seals(Sealed);

impl Seals {
    /// Read anew each time, so a place is sealed from the moment the owner says so.
    pub(crate) fn read(root: &Path) -> Option<Self> {
        let sealed = match std::fs::read(root.join("agent.json")) {
            Ok(agent) => serde_json::from_slice::<Value>(&agent)
                .map_or(Sealed::Unreadable, |agent| Sealed::of(&agent["sealed"])),
            Err(e) if e.kind() == ErrorKind::NotFound => Sealed::Nothing,
            Err(_) => Sealed::Unreadable,
        };
        (sealed != Sealed::Nothing).then_some(Self(sealed))
    }

    /// Where `chat` is: an entry for the chat itself goes before one for its tenant, and that
    /// before one for its sense.
    pub(crate) fn of_chat(&self, arc: &ArcStore, chat: &str) -> Where {
        let chat = plain(chat);
        // The agent's own sessions are in nobody's place.
        let Some((sense, conversation)) = chat.split_once(':') else {
            return Where::Open;
        };
        let Sealed::Places(places) = &self.0 else {
            return Where::Sealed(chat);
        };
        let place_with = |is: &dyn Fn(&Entry) -> bool| {
            let found = places.iter().find(|(_, entries)| entries.iter().any(is));
            found.map(|(name, _)| Where::Sealed(name.clone()))
        };
        if let Some(place) = place_with(&|e| matches!(e, Entry::Chat(c) if plain(c) == chat)) {
            return place;
        }
        if place_with(&|e| matches!(e, Entry::Tenant(_))).is_some() {
            let tenant = arc
                .chat_identity(sense, conversation)
                .map(|(_, _, tenant)| tenant);
            match tenant.ok().flatten().map(|tenant| tenant.to_lowercase()) {
                Some(tenant) => {
                    let place = place_with(&|e| matches!(e, Entry::Tenant(t) if *t == tenant));
                    if let Some(place) = place {
                        return place;
                    }
                }
                None if sense == "teams" => return Where::Unknown,
                None => {}
            }
        }
        place_with(&|e| matches!(e, Entry::Sense(s) if s == sense)).unwrap_or(Where::Open)
    }

    /// Why nothing may go from `session` to the chat `to`, if it mayn't. `None` is somewhere nobody
    /// can name.
    fn refuses(&self, arc: &ArcStore, session: &str, to: Option<&str>) -> Option<&'static str> {
        // What the agent makes by itself was shown nothing sealed.
        let from = chat_behind(arc, session)?;
        if to.is_some_and(|to| from == plain(to)) {
            return None;
        }
        match self.of_chat(arc, &from) {
            Where::Open => None,
            place @ Where::Sealed(_) if to.is_some_and(|to| self.of_chat(arc, to) == place) => None,
            Where::Sealed(_) => Some(
                "this chat is sealed by your owner: nothing goes from it to a chat outside it. \
                 Answer here instead",
            ),
            Where::Unknown => Some(
                "some chats are sealed by your owner, and nothing says whether this is one of \
                 them, so nothing goes from it to another chat. Answer here instead",
            ),
        }
    }
}

/// Whether what `session` writes may go to `conversation` on `sense`, or why not.
pub(crate) fn may_send(
    arc: &ArcStore,
    root: &Path,
    session: &str,
    sense: &str,
    conversation: &str,
) -> Result<(), String> {
    let Some(seals) = Seals::read(root) else {
        return Ok(());
    };
    let to = format!("{}:{conversation}", transport_in(root, sense));
    let refused = seals.refuses(arc, session, Some(&to));
    refused.map_or(Ok(()), |why| Err(why.to_owned()))
}

/// [`may_send`] for what goes to the session `to`: everywhere that one writes has to be allowed.
pub(crate) fn may_reach(
    arc: &ArcStore,
    root: &Path,
    session: &str,
    to: &str,
) -> Result<(), String> {
    let Some(seals) = Seals::read(root) else {
        return Ok(());
    };
    let goes_to: Vec<Option<String>> = [chat_behind(arc, to)]
        .into_iter()
        .chain(writes_to(arc, root, to).into_iter().map(Some))
        .collect();
    let mut refused = (goes_to.iter()).filter_map(|to| seals.refuses(arc, session, to.as_deref()));
    refused.next().map_or(Ok(()), |why| Err(why.to_owned()))
}

/// What the seals say of one turn.
#[derive(Debug, Clone)]
pub(crate) struct Seal {
    seals: Seals,
    /// Where what the turn says goes.
    here: Where,
    /// The one chat it goes to.
    chat: Option<String>,
    session: String,
    /// Whether only the owner reads it, outside every sealed place.
    own: bool,
}

impl Seal {
    /// For a turn of `session`, which works for `chat` and writes to `also`. `owners` says that
    /// only the owner reads it.
    pub(crate) fn read(
        arc: &ArcStore,
        root: &Path,
        session: &str,
        (chat, also): (Option<&str>, &[String]),
        owners: bool,
    ) -> Option<Self> {
        let seals = Seals::read(root)?;
        let goes_to: Vec<&str> = (chat.into_iter())
            .chain(also.iter().map(String::as_str))
            .collect();
        let places = goes_to.iter().map(|chat| seals.of_chat(arc, chat));
        let here = places.reduce(|here, place| match (here, place) {
            (Where::Unknown, _) | (_, Where::Unknown) => Where::Unknown,
            (here, place) if here == place => here,
            _ => Where::Open,
        });
        let here = here.unwrap_or(Where::Unknown);
        let first = goes_to.first().copied();
        let one = first.filter(|first| goes_to.iter().all(|chat| chat == first));
        Some(Self {
            own: owners && here == Where::Open && one.is_some_and(|chat| chat.contains(':')),
            chat: one.map(str::to_owned),
            session: session.to_owned(),
            seals,
            here,
        })
    }

    /// For what goes to other agents, in no chat at all.
    pub(crate) fn for_peers(root: &Path) -> Option<Self> {
        Some(Self {
            seals: Seals::read(root)?,
            here: Where::Open,
            chat: None,
            session: String::new(),
            own: false,
        })
    }

    /// Whether words from `chat` may be shown here; `None` is a chat nobody can name.
    pub(crate) fn shows(&self, arc: &ArcStore, chat: Option<&str>) -> bool {
        let Some(chat) = chat else {
            return self.own;
        };
        self.is_here(chat)
            || match self.seals.of_chat(arc, chat) {
                Where::Open => true,
                Where::Unknown => self.own,
                place @ Where::Sealed(_) => self.here == place,
            }
    }

    /// Whether `chat` is the one this turn writes to.
    pub(crate) fn is_here(&self, chat: &str) -> bool {
        self.chat.as_deref() == Some(chat)
    }

    pub(crate) fn session(&self, arc: &ArcStore, session: &str) -> bool {
        session == self.session || self.shows(arc, chat_behind(arc, session).as_deref())
    }

    /// Whether what has no known chat may be shown here.
    pub(crate) fn own(&self) -> bool {
        self.own
    }

    /// What every turn of an agent with a sealed place is told.
    pub(crate) fn always_said(&self) -> String {
        let sealed = match self.seals.0 == Sealed::Unreadable {
            true => {
                "`sealed` in your agent.json can't be read, so every chat is sealed by itself: \
                 what is said in one is shown in no other"
            }
            false => "some chats are sealed by your owner: what is said in one is shown only there",
        };
        let here = match self.here {
            Where::Sealed(_) => {
                ". This chat is one of them, so nothing from it can be sent to a chat outside it"
            }
            Where::Unknown => {
                ". Nothing says whether this is one, so what has no known chat isn't shown here"
            }
            Where::Open if self.own => {
                ", so you aren't shown it here either. What has no known chat could be from one \
                 of them, and is shown only in your owner's own chat, this one"
            }
            Where::Open => ", so you aren't shown it here, nor what has no known chat",
        };
        format!("{sealed}{here}")
    }
}
