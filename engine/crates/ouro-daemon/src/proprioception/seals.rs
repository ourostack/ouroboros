//! The places nothing leaves: which chats `sealed` in `agent.json` puts in one, and what that
//! keeps out of every other chat, at every trust level and for other agents too.
//!
//! The owner's own chat is outside them as well. Words nobody can place could be from a sealed
//! one, so on an agent that has any they are shown only to the owner alone, and said to be so.

use super::shown::{only_the_owner_reads, plain, turn_of, writes_to};
use crate::heart::copies::from_abroad;
use crate::heart::habit_pause;
use crate::sense_bridge::transport_in;
use ouro_arc::{ArcStore, HabitOrigin, KIND_HABITS, Place, reviewed_in};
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

/// How the id of a wake begins that lists messages that failed and won't run again.
pub(crate) const TOLD_UNANSWERED: &str = "task-unanswered-";

/// Whose words a turn has.
enum From {
    /// A chat's: its own, or the one it was started for.
    Chat(String),
    /// The agent's own, which was shown nothing sealed.
    Own,
    /// Somebody's, and nothing says whose.
    Unknown,
}

/// Whose words `session` has. Further than [`super::shown::chat_behind`] goes: a task saved without
/// its place is from the session that made it, and a review from the one that asked for it.
fn from(arc: &ArcStore, session: &str) -> From {
    let mut session = turn_of(session).to_owned();
    // 9: this file's author, 2027-01-02, a guess: a job makes a task that makes another, and a loop
    // has to end. What is longer counts as unknown.
    for _ in 0..9 {
        match arc.source_for_session(&session, None).map(|s| s.place) {
            Ok(Place::Chat(chat)) => return From::Chat(plain(&chat)),
            Ok(Place::Unknown) => {}
            Err(_) => return From::Unknown,
        }
        let made_by = if let Some(id) = reviewed_in(&session) {
            arc.family_request(id).map(|r| r.map(|r| r.request.session))
        } else if let Some(id) = session.strip_prefix("scheduled:") {
            let made_by = arc.get_scheduled_task(id);
            let made_by = made_by.map(|task| task.and_then(|task| task.body.created_by_session));
            // Such a wake names the messages that failed and has none of their words.
            let wakes = [ouro_arc::UNANSWERED_WAKE, TOLD_UNANSWERED];
            if matches!(made_by, Ok(None)) && wakes.iter().any(|wake| id.starts_with(wake)) {
                return From::Own;
            }
            // Its question has the reason for the pause in it, from whoever paused the habit.
            match made_by {
                Ok(None) if habit_pause::is_question(&session) => {
                    let habit = habit_pause::asked_about(arc, id);
                    habit.map(|habit| habit.map(|habit| format!("habit:{habit}")))
                }
                made_by => made_by,
            }
        } else if let Some(id) = session.strip_prefix("habit:") {
            let habit = arc.get_record(KIND_HABITS, id);
            match habit.map(|habit| habit.and_then(|h| HabitOrigin::from_record(&h.body))) {
                Ok(Some(HabitOrigin::Requested { chat, .. })) => Ok(Some(chat)),
                Ok(_) => return From::Own,
                Err(error) => Err(error),
            }
        } else {
            return From::Own;
        };
        match made_by {
            Ok(Some(by)) => turn_of(&by).clone_into(&mut session),
            _ => return From::Unknown,
        }
    }
    From::Unknown
}

/// The chat `session` has its words from, if that is known.
fn chat_of(arc: &ArcStore, session: &str) -> Option<String> {
    match from(arc, session) {
        From::Chat(chat) => Some(chat),
        From::Own | From::Unknown => None,
    }
}

/// What `agent.json` seals, when it seals anything.
#[derive(Debug, Clone)]
pub(crate) struct Seals(Sealed);

impl Seals {
    /// Read anew each time, so a place is sealed from the moment the owner says so.
    pub(crate) fn read(root: &Path) -> Option<Self> {
        let sealed = match std::fs::read(root.join("agent.json")) {
            Ok(agent) => serde_json::from_slice(&agent)
                .map_or(Sealed::Unreadable, |agent: Value| Sealed::of(&agent)),
            Err(e) if e.kind() == ErrorKind::NotFound => Sealed::Nothing,
            Err(_) => Sealed::Unreadable,
        };
        // Chats are named by their sense's transport, which the owner needn't know.
        let sealed = match sealed {
            Sealed::Places(mut places) => {
                for entry in places.values_mut().flatten() {
                    *entry = match &*entry {
                        Entry::Sense(sense) => Entry::Sense(transport_in(root, sense)),
                        Entry::Chat(chat) => {
                            let (sense, chat) = chat.split_once(':').unwrap_or((chat, ""));
                            Entry::Chat(plain(&format!("{}:{chat}", transport_in(root, sense))))
                        }
                        tenant @ Entry::Tenant(_) => tenant.clone(),
                    };
                }
                Sealed::Places(places)
            }
            sealed => sealed,
        };
        (sealed != Sealed::Nothing).then_some(Self(sealed))
    }

    /// Whether any chat of `sense` is in a sealed place.
    fn any_of(&self, sense: &str) -> bool {
        let Sealed::Places(places) = &self.0 else {
            return true;
        };
        places.values().flatten().any(|entry| match entry {
            Entry::Sense(s) => s == sense,
            Entry::Chat(chat) => chat.split_once(':').is_some_and(|(s, _)| s == sense),
            Entry::Tenant(_) => false,
        })
    }

    /// What `session` may be read together with: whatever this is the same for.
    pub(crate) fn beside(&self, arc: &ArcStore, session: &str) -> String {
        match chat_of(arc, session).map(|chat| self.of_chat(arc, &chat)) {
            Some(Where::Open) => String::new(),
            Some(Where::Sealed(place)) => format!("in {place}"),
            Some(Where::Unknown) | None => session.to_owned(),
        }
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
        if let Some(place) =
            place_with(&|e| matches!(e, Entry::Chat(c) if c.eq_ignore_ascii_case(&chat)))
        {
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
    fn refuses(
        &self,
        arc: &ArcStore,
        root: &Path,
        session: &str,
        to: Option<&str>,
    ) -> Option<&'static str> {
        let from = match from(arc, session) {
            From::Chat(chat) => chat,
            From::Own => return None,
            // The machine it runs on knows, and has looked.
            From::Unknown if from_abroad(session).is_some() => return None,
            From::Unknown => {
                let owners = to.is_some_and(|to| {
                    self.of_chat(arc, to) == Where::Open && only_the_owner_reads(arc, root, to)
                });
                return (!owners).then_some(
                    "some chats are sealed by your owner, and nothing says which chat this is \
                     for, so it can write only to your owner's own chat",
                );
            }
        };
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
    let refused = seals.refuses(arc, root, session, Some(&to));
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
    let goes_to: Vec<Option<String>> = [chat_of(arc, to)]
        .into_iter()
        .chain(writes_to(arc, root, to).into_iter().map(Some))
        .collect();
    let mut refused =
        (goes_to.iter()).filter_map(|to| seals.refuses(arc, root, session, to.as_deref()));
    refused.next().map_or(Ok(()), |why| Err(why.to_owned()))
}

/// Whether what `session` writes may be put where anybody reads it, or why not.
pub(crate) fn may_publish(arc: &ArcStore, root: &Path, session: &str) -> Result<(), String> {
    let refused = Seals::read(root).and_then(|seals| seals.refuses(arc, root, session, None));
    refused.map_or(Ok(()), |why| Err(why.to_owned()))
}

/// Where a habit that `session` writes is from, when some chats are sealed: `known`, or the chat its
/// words have. One whose chat nobody can name is from `session`, which [`from`] then follows.
pub(crate) fn habit_origin(
    arc: &ArcStore,
    root: &Path,
    (session, at_ms): (&str, u64),
    known: Option<HabitOrigin>,
) -> Option<HabitOrigin> {
    if matches!(known, Some(HabitOrigin::Requested { .. })) || Seals::read(root).is_none() {
        return known;
    }
    let chat = match from(arc, session) {
        From::Own => return known,
        From::Chat(chat) => chat,
        From::Unknown => turn_of(session).to_owned(),
    };
    Some(HabitOrigin::Requested {
        by: "somebody there".into(),
        chat,
        at_ms,
    })
}

/// Whether `session` may change a habit from `origin`, or why not: what it writes there is read
/// wherever that habit's runs write.
pub(crate) fn may_change_habit(
    arc: &ArcStore,
    root: &Path,
    session: &str,
    origin: Option<&HabitOrigin>,
) -> Result<(), String> {
    let to = match origin {
        Some(HabitOrigin::Requested { chat, .. }) => chat_of(arc, chat),
        Some(HabitOrigin::SelfMade) | None => None,
    };
    let refused =
        Seals::read(root).and_then(|seals| seals.refuses(arc, root, session, to.as_deref()));
    refused.map_or(Ok(()), |why| {
        Err(format!(
            "this habit isn't from this chat: {why}. A new habit made here stays here"
        ))
    })
}

/// Whether the computer's own copy of every chat of `sense` may be read, or why not: it doesn't say
/// which of them are sealed.
pub(crate) fn may_read_copy(root: &Path, sense: &str) -> Result<(), String> {
    match Seals::read(root).is_some_and(|seals| seals.any_of(&transport_in(root, sense))) {
        true => Err(format!(
            "a chat of `{sense}` is sealed by your owner, and this computer's own copy of those \
             chats can't be read without it, so it isn't read at all. What was said to you in a \
             chat is in your own records: look with `look_up`"
        )),
        false => Ok(()),
    }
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
        let made_for = chat.map_or_else(|| chat_of(arc, session), |chat| Some(chat.to_owned()));
        let goes_to: Vec<&str> = (made_for.as_deref().into_iter())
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
        session == self.session || self.shows(arc, chat_of(arc, session).as_deref())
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
