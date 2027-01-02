//! May this be shown here? The one answer for words from another chat, asked before they are added
//! to a turn.
//!
//! What somebody asked to have kept from a person, or from everybody, isn't shown where that person
//! reads, and neither is that they asked. friends keeps what they said as a stated limit, with who
//! it keeps it from and the chat it was said in. While it holds, that whole chat is held back there,
//! and what was made from it: which of its words the limit meant isn't on record. Only somebody's
//! own words count. What the agent worries about by itself holds nothing back, and a limit that
//! doesn't say whose it is counts as somebody's.
//!
//! The owner's own chat is shown all of it. So is one where everybody reading was there when it was
//! said.
//!
//! Before all that, nothing from a place the owner sealed is shown outside it: see [`super::seals`].

use super::limits::{Limit, is_over, stated};
use super::now_board::sender_of;
use super::seals::Seal;
use super::steering::Steering;
use crate::heart::copies::from_abroad;
use crate::heart::hand_off::{job_in, of};
use crate::heart::keep_checking;
use crate::sense_bridge::transport_in;
use ouro_arc::{
    ArcStore, KIND_HABITS, KIND_SCHEDULED_TASKS, Moment, Place, ScheduledTask, parse_iso8601_utc_ms,
};
use ouro_core::exec::ToolContext;
use ouro_core::waiting::BESIDE;
use ouro_mind::now::Piece;
use ouro_sense_host::friends::{BundleFriends, FriendDirectory};
use ouro_sense_host::identity::{GroupChat, Participant, group_chat};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

/// Said in every Family chat but the owner's own, whether or not anything is kept from it: a line that came only with a
/// secret would tell there is one.
const ALWAYS_SAID: &str = "here you aren't shown what somebody asked you to keep from a person who \
     reads this chat, nor whether anybody did. This line is in every Family chat except one \
     known to be only your owner's, so it says nothing of this one";

/// Said of a hit that nobody can place, where it is shown at all.
pub(crate) const NO_PLACE: &str = "not known, so it could be from a chat your owner sealed";

/// The field of a call to another of the agent's machines that says who reads what it answers.
/// Empty for the owner alone.
pub(crate) const READ_BY: &str = "read_by";

/// Who reads a turn's chat, and what is kept from them.
#[derive(Debug, Clone, Default)]
pub(crate) struct Shown {
    /// Empty for the agent's own turns and the owner's.
    readers: Readers,
    /// Whether one of them is nobody the agent has a record of, who could be anybody.
    strangers: bool,
    /// Their first names, as a peer's limits name people.
    names: BTreeSet<String>,
    /// The chats held back from them, without a thread.
    chats: BTreeSet<String>,
    /// What the limits that hold them back say.
    limits: BTreeSet<String>,
    /// What the sealed places keep from here, on an agent that has any.
    seal: Option<Seal>,
}

#[derive(Debug, Clone, Default)]
struct Readers {
    /// By friend id, or by handle for somebody no record claims.
    who: BTreeSet<String>,
    /// Whether others may read too: the chat doesn't say who all is in it.
    and_others: bool,
}

impl Readers {
    fn nobody(&self) -> bool {
        self.who.is_empty() && !self.and_others
    }

    fn add(&mut self, more: Self) {
        self.who.extend(more.who);
        self.and_others |= more.and_others;
    }

    fn of_group(group: &GroupChat) -> BTreeSet<String> {
        let ids = group.participants.iter().map(|p| match &p.friend {
            Some((_, id)) => id.clone(),
            None => p.handle.clone(),
        });
        ids.collect()
    }
}

/// Who reads `chat`, by the last message there up to `at_ms`, or whoever it is named after when
/// nobody had written there. `None` when neither says.
fn readers_of(arc: &ArcStore, root: &Path, chat: &str, at_ms: u64) -> Option<Readers> {
    let chat = plain(chat);
    let (transport, conversation) = chat.split_once(':')?;
    let friends = BundleFriends::new(root);
    let sql = "SELECT json_extract(payload, '$.params') FROM inbound_journal
        WHERE transport = ?1 AND json_extract(payload, '$.params.conversation_id')
            IN (?2, 'iMessage;-;' || ?2, 'SMS;-;' || ?2, 'RCS;-;' || ?2, 'any;-;' || ?2,
                'iMessage;+;' || ?2, 'SMS;+;' || ?2, 'RCS;+;' || ?2, 'any;+;' || ?2)
        AND received_at_ms <= CAST(?3 AS INTEGER) ORDER BY seq DESC LIMIT 1";
    let found = arc.find_payload(sql, &[transport, conversation, &at_ms.to_string()]);
    let Some(params) = found.ok()? else {
        let named = friends.lookup_in_tenant(transport, conversation, None)?;
        return Some(Readers {
            who: BTreeSet::from([named.id]),
            and_others: false,
        });
    };
    let meta = &params["transport_meta"];
    let tenant = meta.get("tenant_id").or_else(|| meta.get("tenantId"));
    let tenant = tenant.and_then(Value::as_str);
    let handle = params["sender_external_id"].as_str();
    let sender = handle.map(|handle| {
        let known = friends.lookup_in_tenant(transport, handle, tenant);
        known.map_or_else(|| handle.to_owned(), |friend| friend.id)
    });
    let Some(group) = group_chat(&friends, transport, tenant, meta) else {
        return Some(Readers {
            and_others: sender.is_none(),
            who: sender.into_iter().collect(),
        });
    };
    let count = group.participants.len() as u64;
    let mut who = Readers::of_group(&group);
    who.extend(sender);
    Some(Readers {
        who,
        and_others: count == 0 || meta["participant_count"].as_u64() != Some(count),
    })
}

/// `chat` without a thread, and as every machine writes it: Messages has one chat as
/// `iMessage;-;+1555…` here and `any;-;+1555…` there.
pub(super) fn plain(chat: &str) -> String {
    let chat = chat.split_once('#').map_or(chat, |(chat, _)| chat);
    let Some((transport, conversation)) = chat.split_once(':') else {
        return chat.to_owned();
    };
    let address = [";-;", ";+;"]
        .iter()
        .find_map(|mark| Some(conversation.split_once(mark)?.1));
    format!("{transport}:{}", address.unwrap_or(conversation))
}

/// The chat `session` works for: its own, or the one a job or a habit was asked for in.
pub(super) fn chat_behind(arc: &ArcStore, session: &str) -> Option<String> {
    match arc.source_for_session(turn_of(session), None).ok()?.place {
        Place::Chat(chat) => Some(plain(&chat)),
        Place::Unknown => None,
    }
}

/// The turn that `session` is part of, as the machine it runs on names it.
pub(super) fn turn_of(session: &str) -> &str {
    let session = from_abroad(session).unwrap_or(session);
    let session = session.split("/sub-").next().unwrap_or(session);
    session.strip_suffix(BESIDE).unwrap_or(session)
}

/// Whether the owner, and nobody else, reads `chat`.
pub(super) fn only_the_owner_reads(arc: &ArcStore, root: &Path, chat: &str) -> bool {
    let owner = ouro_sense_host::friends::owner_of(BundleFriends::new(root).records());
    let readers = readers_of(arc, root, chat, i64::MAX.unsigned_abs());
    owner
        .zip(readers)
        .is_some_and(|(owner, readers)| !readers.and_others && readers.who == [owner.id].into())
}

/// The chats the job `session` runs will write to, beside the one it was asked for in.
pub(super) fn writes_to(arc: &ArcStore, root: &Path, session: &str) -> Vec<String> {
    let Some(id) = job_in(session) else {
        return Vec::new();
    };
    let task = arc.get_scheduled_task(id).ok().flatten();
    let target = task.and_then(|t| t.body.target_sense.zip(t.body.target_conversation_id));
    let answer = of(arc, id).and_then(|job| {
        let to = job.answer_to?;
        let (sense, chat) = (to["sense"].as_str()?, to["conversation_id"].as_str()?);
        Some((sense.to_owned(), chat.to_owned()))
    });
    let chats = target.into_iter().chain(answer);
    chats
        .map(|(sense, chat)| plain(&format!("{}:{chat}", transport_in(root, &sense))))
        .collect()
}

/// The chats an impression or a limit was made from, as friends keeps them.
fn rooms(root: &Path, kept: &Value) -> Vec<String> {
    let rooms = kept["evidence"].as_array().into_iter().flatten();
    let rooms = rooms.filter_map(|said| said["room"].as_str());
    rooms
        .map(|room| {
            let (sense, chat) = room.split_once(':').unwrap_or((room, ""));
            plain(&format!("{}:{chat}", transport_in(root, sense)))
        })
        .collect()
}

/// The sessions the `kind` record `id` says it is from.
fn sessions_of(kind: &str, id: &str, body: &Value) -> Vec<String> {
    let origin = &body["origin"];
    let asked = origin["key"].as_str().map(|key| match &origin["channel"] {
        Value::String(channel)
            if !channel.is_empty() && !key.starts_with(&format!("{channel}:")) =>
        {
            format!("{channel}:{key}")
        }
        _ => key.to_owned(),
    });
    let named = ["session", "session_id", "created_by_session"]
        .iter()
        .filter_map(|field| body[field].as_str().map(str::to_owned));
    // A habit's own record says which chat it was asked for in.
    let habit = (kind == KIND_HABITS).then(|| format!("habit:{id}"));
    asked.into_iter().chain(named).chain(habit).collect()
}

/// The lines of the diary and the notes from a chat that is `from`, and those of friends' profiles
/// made from what is `said`, each trimmed. A line whose source can't be read is always one.
fn lines_where(
    arc: &ArcStore,
    root: &Path,
    from: &mut dyn FnMut(Option<String>) -> bool,
    said: &dyn Fn(&Value) -> bool,
) -> Result<HashSet<String>, String> {
    let lines = arc
        .line_places(root)
        .map_err(|e| format!("couldn't read where your notes come from: {e}"))?;
    let lines = lines.into_iter().filter(|(_, place)| match place {
        Some(Place::Chat(chat)) => from(Some(plain(chat))),
        Some(Place::Unknown) => from(None),
        None => true,
    });
    let mut found: HashSet<String> = lines.map(|(line, _)| line).collect();
    let dir = root.join("friends");
    for friend in BundleFriends::new(root).records() {
        // One that can't be read isn't in the friend's profile either.
        let kept = ouro_arc::friend_impressions(&dir, &friend.id).unwrap_or_default();
        let lines = kept.iter().filter(|kept| said(kept));
        for line in lines.filter_map(ouro_arc::friend_world_line) {
            found.extend(line.lines().map(|l| l.trim().to_owned()));
        }
    }
    Ok(found)
}

/// How a picture that quotes `fact` begins it, also when it gives the first sentence alone.
fn beginning(fact: &str) -> Option<&str> {
    // 6 and 30 characters: this file's author, 2027-01-02, a guess: short enough to be there when
    // friends cuts the fact, long enough not to be in every other line.
    let line = fact.trim().lines().next()?.trim_end();
    let end = line.char_indices().nth(30).map_or(line.len(), |(at, _)| at);
    // unseen: it is only searched for
    let line = &line[..end];
    let sentence = line.match_indices(['.', '!', '?']).find(|(at, _)| *at >= 6);
    let begins = sentence.map_or(line, |(at, _)| &line[..at]);
    (!begins.is_empty()).then_some(begins)
}

impl Shown {
    /// What `session`'s turn may be shown, `friend` being whom it answers and `group` who else
    /// reads along.
    pub(crate) fn to(
        arc: &ArcStore,
        root: &Path,
        session: &str,
        friend: Option<&str>,
        group: Option<&GroupChat>,
        now_ms: u64,
    ) -> Self {
        let friends = BundleFriends::new(root).records();
        let mut readers = Readers {
            who: friend.map(str::to_owned).into_iter().collect(),
            and_others: false,
        };
        readers
            .who
            .extend(group.map(Readers::of_group).unwrap_or_default());
        // A job, a habit or an approved turn doesn't say who reads what it writes. Its chat does.
        let here = chat_behind(arc, session);
        if let Some(read) = (here.as_deref()).and_then(|chat| readers_of(arc, root, chat, now_ms)) {
            readers.add(read);
        }
        // Somebody reads along, and nothing says who.
        readers.and_others |= group.is_some() && here.is_some() && readers.nobody();
        let writes_to = writes_to(arc, root, session);
        for chat in &writes_to {
            let read = readers_of(arc, root, chat, now_ms);
            readers.add(read.unwrap_or(Readers {
                who: BTreeSet::new(),
                and_others: true,
            }));
        }
        let owner = ouro_sense_host::friends::owner_of(friends.iter().cloned());
        let only_the_owner = !readers.and_others
            && owner.is_some_and(|owner| readers.who.iter().all(|id| *id == owner.id));
        // Nobody is named in the owner's terminal.
        let owners = match readers.nobody() {
            true => session.starts_with("cli:"),
            false => only_the_owner,
        };
        let goes_to = (here.as_deref(), writes_to.as_slice());
        let sealed = Self::sealed(arc, root, session, goes_to, owners);
        if only_the_owner || readers.nobody() {
            return sealed;
        }
        let named = friends.iter().filter(|f| readers.who.contains(&f.id));
        let mut shown = Self {
            names: named.filter_map(super::peer_board::first).collect(),
            strangers: readers.and_others
                || (readers.who.iter()).any(|id| friends.iter().all(|f| f.id != *id)),
            readers,
            ..sealed
        };
        for limit in stated(root) {
            // friends shows one before it starts, so it is held back by then.
            if is_over(&limit, now_ms) || !shown.keeps(&limit) {
                continue;
            }
            let said = (limit["evidence"].as_array().into_iter().flatten()).filter_map(|said| {
                let (sense, conversation) = said["room"].as_str()?.split_once(':')?;
                let at = parse_iso8601_utc_ms(said["at"].as_str()?).ok()?;
                let chat = format!("{}:{conversation}", transport_in(root, sense));
                Some((plain(&chat), at))
            });
            let heard = |(chat, at): &(String, u64)| {
                // Nobody can say who else was there, but they read the same chat.
                if shown.readers.and_others {
                    return here.iter().chain(&writes_to).all(|read| read == chat);
                }
                readers_of(arc, root, chat, *at)
                    .is_some_and(|there| shown.readers.who.is_subset(&there.who))
            };
            let (heard, kept): (Vec<_>, Vec<_>) = said.partition(heard);
            if heard.is_empty() {
                let text = limit["text"].as_str().map(str::trim);
                let text = text.filter(|text| !text.is_empty());
                shown.limits.extend(text.map(str::to_owned));
            }
            // Hearing that there is a secret isn't hearing what it is.
            shown.chats.extend(kept.into_iter().map(|(chat, _)| chat));
        }
        shown
    }

    /// What only the sealed places hold back, the limits that were set there among it.
    fn sealed(
        arc: &ArcStore,
        root: &Path,
        session: &str,
        goes_to: (Option<&str>, &[String]),
        owners: bool,
    ) -> Self {
        Self::behind(arc, root, Seal::read(arc, root, session, goes_to, owners))
    }

    /// What goes to other agents: whom the limits keep their words from is theirs to check.
    pub(crate) fn to_peers(arc: &ArcStore, root: &Path) -> Self {
        Self::behind(arc, root, Seal::for_peers(root))
    }

    fn behind(arc: &ArcStore, root: &Path, seal: Option<Seal>) -> Self {
        let mut shown = Self {
            seal,
            ..Self::default()
        };
        if shown.seal.is_some() {
            let kept = stated(root);
            let kept = kept.filter(|limit| !shown.made_where_shown(arc, root, limit));
            let said = kept.filter_map(|limit| Some(limit["text"].as_str()?.trim().to_owned()));
            shown.limits = said.filter(|said| !said.is_empty()).collect();
        }
        shown
    }

    /// Whether one of the chats `kept`, an impression or a limit, was made from may be shown here.
    fn made_where_shown(&self, arc: &ArcStore, root: &Path, kept: &Value) -> bool {
        let rooms = rooms(root, kept);
        if rooms.is_empty() {
            return self.unplaced();
        }
        rooms.iter().any(|chat| self.chat(arc, Some(chat)))
    }

    /// Whether nothing at all is held back.
    fn all(&self) -> bool {
        self.chats.is_empty() && self.seal.is_none()
    }

    /// Whether a limit holds back a chat of `transport`.
    pub(crate) fn holds_in(&self, transport: &str) -> bool {
        let of_it = |chat: &String| chat.split_once(':').is_some_and(|(on, _)| on == transport);
        self.chats.iter().any(of_it)
    }

    /// Whether what was said in `chat` may be shown here; `None` is a chat nobody can name.
    fn chat(&self, arc: &ArcStore, chat: Option<&str>) -> bool {
        chat.is_none_or(|chat| !self.chats.contains(chat))
            && self.seal.as_ref().is_none_or(|seal| seal.shows(arc, chat))
    }

    /// Whether any place is sealed.
    pub(crate) fn any_sealed(&self) -> bool {
        self.seal.is_some()
    }

    /// Whether what has no known chat, such as a card, may be shown here.
    pub(crate) fn unplaced(&self) -> bool {
        self.seal.as_ref().is_none_or(Seal::own)
    }

    /// Whether what has no known chat is shown here and has to say so, because it could be from a
    /// sealed place.
    pub(crate) fn marks_unplaced(&self) -> bool {
        self.seal.as_ref().is_some_and(Seal::own)
    }

    /// [`Self::to`] for what a tool call of `ctx` reads: a sub-agent's findings go to the turn that
    /// started it.
    pub(crate) fn to_call(
        arc: &ArcStore,
        root: &Path,
        steering: Option<&Steering>,
        ctx: &ToolContext,
        now_ms: u64,
    ) -> Self {
        let turn = (0..ctx.subagent_depth).fold(ctx.session_id.as_str(), |turn, _| {
            turn.rsplit_once('/').map_or(turn, |(parent, _)| parent)
        });
        let (friend, mut group) = steering.map(|s| s.readers(turn)).unwrap_or_default();
        let read_by = steering.and_then(|s| s.read_by(turn));
        // One nobody has a record of, when that machine doesn't say: the chat behind the call may
        // be known here, and not who else its answer goes to.
        let unsaid = || from_abroad(turn).map(|_| vec!["somebody it didn't name".to_owned()]);
        if let Some(who) = read_by.or_else(unsaid) {
            if who.is_empty() {
                let (chat, also) = (chat_behind(arc, turn), writes_to(arc, root, turn));
                return Self::sealed(arc, root, turn, (chat.as_deref(), &also), true);
            }
            let participants = who.into_iter().map(|handle| Participant {
                handle,
                ..Participant::default()
            });
            group = Some(GroupChat {
                participants: participants.collect(),
                ..GroupChat::default()
            });
        }
        Self::to(arc, root, turn, friend.as_deref(), group.as_ref(), now_ms)
    }

    /// Whether `limit` keeps something from a reader. One that only says how to treat somebody
    /// ("don't text her") is `secret: false`. friends takes one that doesn't say for a secret, and
    /// one somebody set about themselves for none.
    fn keeps(&self, limit: &Value) -> bool {
        let secret = limit["secret"].as_bool();
        let (about, by) = (limit["about"]["person"].as_str(), limit["saidBy"].as_str());
        if by == Some("agent") || secret == Some(false) {
            return false;
        }
        match about {
            Some(about) if Some(about) == by => {
                secret == Some(true)
                    && (self.strangers || self.readers.who.iter().any(|reader| reader != about))
            }
            Some(about) => self.strangers || self.readers.who.contains(about),
            None => limit["about"]["room"].is_string(),
        }
    }

    /// Whether what `session` said, was told or made may be shown here. One whose chat isn't known
    /// may, as before places were kept, unless some place is sealed.
    pub(crate) fn session(&self, arc: &ArcStore, session: &str) -> bool {
        !self.keeps_chat_of(arc, session)
            && !self.checks_held_card(arc, session)
            && (self.seal.as_ref()).is_none_or(|seal| seal.session(arc, session))
    }

    /// Whether `session` is a check of a card that isn't shown here.
    fn checks_held_card(&self, arc: &ArcStore, session: &str) -> bool {
        let id = turn_of(session).strip_prefix("scheduled:");
        let Some(id) = id.filter(|id| !self.all() && keep_checking::is_check(id)) else {
            return false;
        };
        let task = arc.get_scheduled_task(id);
        task.is_ok_and(|task| task.is_some_and(|task| self.is_of_held_card(arc, &task.body)))
    }

    fn is_of_held_card(&self, arc: &ArcStore, task: &ScheduledTask) -> bool {
        let held = |card| !self.held_cards(arc).is_ok_and(|held| !held.contains(card));
        keep_checking::card_checked(task).is_some_and(held)
    }

    /// Whether a limit holds back the chat behind `session`.
    fn keeps_chat_of(&self, arc: &ArcStore, session: &str) -> bool {
        !self.chats.is_empty()
            && chat_behind(arc, session).is_some_and(|chat| self.chats.contains(&chat))
    }

    /// Whether `task`, and what it asks, may be shown here.
    pub(crate) fn task(&self, arc: &ArcStore, task: &ScheduledTask) -> bool {
        let by = task.created_by_session.as_deref();
        self.all()
            || self.saved_from(arc, KIND_SCHEDULED_TASKS, &task.id, by.is_some())
                && by.is_none_or(|by| self.session(arc, by))
                && !self.is_of_held_card(arc, task)
    }

    /// Whether the place the `kind` record `id` was saved from may be shown here. When nothing was
    /// kept of it, the session it `names` says.
    fn saved_from(&self, arc: &ArcStore, kind: &str, id: &str, names: bool) -> bool {
        let source = arc.record_source(kind, id);
        source.is_ok_and(|source| match source.place {
            Place::Chat(chat) => self.chat(arc, Some(&plain(&chat))),
            Place::Unknown => names || self.unplaced(),
        })
    }

    /// Whether the problem report `entry` may be shown here, by the sessions that made it.
    pub(crate) fn report(&self, arc: &ArcStore, entry: &Value) -> bool {
        let sealed = entry[crate::nerves::friction::SEALED_SESSIONS].as_array();
        let by = [&entry["first_session_id"], &entry["last_session_id"]];
        let by = by.into_iter().chain(sealed.into_iter().flatten());
        (by.filter_map(Value::as_str)).all(|by| self.session(arc, by))
    }

    /// Whom this is for, as another of the agent's machines is told it ([`READ_BY`]). `None` when
    /// some of them aren't known, which that machine then takes it for.
    pub(crate) fn read_by(&self) -> Option<&BTreeSet<String>> {
        (!self.readers.and_others).then_some(&self.readers.who)
    }

    /// Whether the `kind` record `id` may be shown here: where it was saved from is kept beside it
    /// or in its `body`.
    pub(crate) fn record(&self, arc: &ArcStore, kind: &str, id: &str, body: &Value) -> bool {
        if self.all() {
            return true;
        }
        let sessions = sessions_of(kind, id, body);
        self.saved_from(arc, kind, id, !sessions.is_empty())
            && sessions.iter().all(|s| self.session(arc, s))
    }

    /// Whether the `kind` record `id` is shown here and has to say that its chat isn't known.
    pub(crate) fn marks_record(&self, arc: &ArcStore, kind: &str, id: &str, body: &Value) -> bool {
        let unknown = || {
            let source = arc.record_source(kind, id);
            !source.is_ok_and(|source| matches!(source.place, Place::Chat(_)))
        };
        let sessions = || sessions_of(kind, id, body);
        self.marks_unplaced()
            && unknown()
            && sessions().iter().all(|s| chat_behind(arc, s).is_none())
    }

    /// The cards, by folder, that a chat wrote whose words aren't shown here. One that no chat is
    /// known to have written is for [`Self::unplaced`].
    pub(crate) fn held_cards(&self, arc: &ArcStore) -> Result<HashSet<String>, String> {
        if self.all() {
            return Ok(HashSet::new());
        }
        let cards = arc
            .card_places()
            .map_err(|e| format!("couldn't read which chats your cards are from: {e}"))?;
        let held = cards.into_iter().filter(|(_, place)| match place {
            Place::Chat(chat) => !self.chat(arc, Some(&plain(chat))),
            Place::Unknown => !self.unplaced(),
        });
        Ok(held.map(|(card, _)| card).collect())
    }

    /// The lines of the diary, the notes and friends' profiles that aren't shown here, each
    /// trimmed.
    pub(crate) fn held_lines(
        &self,
        arc: &ArcStore,
        root: &Path,
    ) -> Result<HashSet<String>, String> {
        if self.all() {
            return Ok(HashSet::new());
        }
        let mut shown_from = BTreeMap::new();
        let mut held = |chat: Option<String>| {
            let shown = shown_from.entry(chat);
            !*shown.or_insert_with_key(|chat| self.chat(arc, chat.as_deref()))
        };
        lines_where(arc, root, &mut held, &|said| {
            !self.made_where_shown(arc, root, said)
        })
    }

    /// Those of them that are shown here and have to say that their chat isn't known.
    pub(crate) fn marked_lines(
        &self,
        arc: &ArcStore,
        root: &Path,
    ) -> Result<HashSet<String>, String> {
        if !self.marks_unplaced() {
            return Ok(HashSet::new());
        }
        lines_where(arc, root, &mut |chat| chat.is_none(), &|said| {
            rooms(root, said).is_empty()
        })
    }

    /// What friends has of anybody from chats that aren't shown here.
    pub(crate) fn held_facts(&self, arc: &ArcStore, root: &Path) -> Vec<String> {
        if self.all() {
            return Vec::new();
        }
        let dir = root.join("friends");
        let friends = BundleFriends::new(root).records().into_iter();
        let kept =
            friends.flat_map(|f| ouro_arc::friend_impressions(&dir, &f.id).unwrap_or_default());
        let held = kept.filter(|said| !self.made_where_shown(arc, root, said));
        held.filter_map(|said| said["text"].as_str().map(str::to_owned))
            .collect()
    }

    /// Whether `m` may be shown here: both the chat it went to and the one that sent it must be.
    pub(crate) fn moment(&self, arc: &ArcStore, m: &Moment) -> bool {
        // What came to this very chat isn't from elsewhere, whoever sent it.
        let came_here = || {
            let seal = self.seal.as_ref();
            seal.is_some_and(|s| chat_behind(arc, &m.session).is_some_and(|c| s.is_here(&c)))
        };
        self.session(arc, &m.session)
            && sender_of(&m.key).is_none_or(|from| {
                self.session(arc, from) || !self.keeps_chat_of(arc, from) && came_here()
            })
    }

    pub(crate) fn limit(&self, limit: &Limit) -> bool {
        // A peer's names people by first name, and one from before this doesn't say if it's secret.
        let from_peer = limit.rests_on.is_empty();
        let names_a_reader = self.strangers || self.names.contains(&limit.about);
        // Nor whose it is when it is their own, kept from everybody else.
        let their_own = limit.secret == Some(true) && limit.said_by.is_none();
        let kept_by_a_peer = from_peer
            && !self.readers.nobody()
            && limit.secret != Some(false)
            && (names_a_reader || their_own);
        !self.limits.contains(limit.text.trim()) && !kept_by_a_peer
    }

    /// friends' picture without what it says of a limit held back here. friends shows a person's
    /// limits wherever they are, each on a line of its own, with the words as they were said: those
    /// can be several lines. Nor what it says of `held`, the facts from chats held back here.
    pub(crate) fn picture(&self, mut pieces: Vec<Piece>, held: &[String]) -> Vec<Piece> {
        let held: Vec<&str> = held.iter().filter_map(|fact| beginning(fact)).collect();
        for piece in &mut pieces {
            for said in &self.limits {
                let quoted = format!("\"{said}\"");
                let mut from = 0;
                while let Some(at) = piece.text[from..].find(&quoted).map(|at| from + at) {
                    let end = at + quoted.len();
                    let start = piece.text[..at].rfind('\n').unwrap_or(0);
                    if !piece.text[start..at].contains("limit") {
                        from = end;
                        continue;
                    }
                    let rest = piece.text[end..].find('\n');
                    let end = rest.map_or(piece.text.len(), |rest| end + rest);
                    piece.text.replace_range(start..end, "");
                    from = start;
                }
            }
            if held.iter().any(|fact| piece.text.contains(fact)) {
                let lines = piece.text.split_inclusive('\n');
                let shown = lines.filter(|line| held.iter().all(|fact| !line.contains(fact)));
                piece.text = shown.collect();
            }
        }
        pieces
    }

    /// What a turn is told of all this: one that others than the owner read, and every turn of an
    /// agent that has a sealed place.
    pub(crate) fn always_said(&self) -> Option<String> {
        let kept = (!self.readers.nobody()).then(|| ALWAYS_SAID.to_owned());
        let sealed = self.seal.as_ref().map(Seal::always_said);
        let said: Vec<String> = sealed.into_iter().chain(kept).collect();
        (!said.is_empty()).then(|| said.join(". "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept_from(reader: &str, limits: &[&str]) -> Shown {
        Shown {
            readers: Readers {
                who: BTreeSet::from([format!("friend-{reader}")]),
                and_others: false,
            },
            names: BTreeSet::from([reader.to_owned()]),
            limits: limits.iter().map(|&said| said.to_owned()).collect(),
            ..Shown::default()
        }
    }

    #[test]
    fn friends_picture_loses_the_whole_of_a_limit_and_nothing_else() {
        let shown = kept_from("Pia", &["not a word to Pia\nit's a surprise", "no calls"]);
        let limit = "About Pia, next: limit, in Mum's words, from Jan 8: \"not a word to Pia\nit's \
             a surprise\" (Mum said, Jan 2).";
        let whole = format!("Room: 1:1.\n{limit}\nPace: 2 messages; Kit wrote \"no calls\".");
        let pieces = vec![whole.into(), format!("\n{limit}").into()];
        let left: String = (shown.picture(pieces, &[]).into_iter())
            .map(|p| p.text)
            .collect();
        assert_eq!(
            left,
            "Room: 1:1.\nPace: 2 messages; Kit wrote \"no calls\"."
        );
    }

    #[test]
    fn what_a_peer_was_told_to_keep_of_somebody_is_not_shown_to_others() {
        let own = Limit {
            about: "Mum".into(),
            text: "don't tell anyone I'm moving".into(),
            secret: Some(true),
            ..Limit::default()
        };
        assert!(!kept_from("Pia", &[]).limit(&own));
        // The agent's own turns and the owner's.
        assert!(Shown::default().limit(&own));
    }

    /// Every spot that adds words to a turn, and how the one question above is answered there. A
    /// new one fails here until it asks [`super::Shown`] or says why it needn't.
    const SPOTS: &[(&str, &str, &str)] = &[
        ("lib.rs", "&news", "what this chat got since"),
        (
            "lib.rs",
            "request_lines",
            "this chat's own sends and questions",
        ),
        ("lib.rs", "REMARK", "a fixed line"),
        (
            "lib.rs",
            "&self.redactor.redact(record)",
            "who the reader is",
        ),
        (
            "lib.rs",
            "&self.redactor.redact(&owed)",
            "the reader's own asks",
        ),
        ("lib.rs", "pieces", "asks: Shown::picture"),
        (
            "lib.rs",
            "&limits.unwrap_or_default()",
            "asks: limits::told",
        ),
        (
            "lib.rs",
            "room_left::redacted(lines, hide)",
            "asks: now_board::View",
        ),
        ("lib.rs", "&injected.join(\"\\n\")", "what hooks add"),
        (
            "lib.rs",
            "&started.injected_context.join(\"\\n\")",
            "what hooks add",
        ),
        (
            "lib.rs",
            "&said.unwrap_or_default()",
            "asks: Shown, and Applies has its own audience",
        ),
        (
            "lib.rs",
            "&read.unwrap_or_default()",
            "how this chat's own room reads",
        ),
        (
            "lib.rs",
            "&cards.related.unwrap_or_default()",
            "asks: Shown::held_cards, in Desk::seen_by",
        ),
        (
            "lib.rs",
            "&cards.changed.unwrap_or_default()",
            "asks: Shown::held_cards, in Desk::seen_by",
        ),
        (
            "lib.rs",
            "after_cards.trim_start_matches('\\n')",
            "what the spots above it added",
        ),
        (
            "lib.rs",
            "&late_skills(history)",
            "skills, by this chat's words",
        ),
        ("lib.rs", "news", "what this chat got since"),
        (
            "rest.rs",
            "&daemon.redactor.redact(&facts)",
            "this room's own facts",
        ),
        ("rest.rs", "vec![line]", "this chat's own rhythm"),
        ("version_notice.rs", "&text", "what a release changed"),
        ("heart/scheduler.rs", "&line", "what started the habit"),
        (
            "heart/scheduler.rs",
            "&self.redactor.redact(&text)",
            "asks: costs::jumps_untold",
        ),
        (
            "heart/scheduler.rs",
            "&limits.unwrap_or_default()",
            "asks: limits::told",
        ),
        (
            "heart/scheduler.rs",
            "&text",
            "asks: inner::shared_now, by its View",
        ),
        (
            "heart/scheduler.rs",
            "&said.unwrap_or_default()",
            "asks: Shown, and Applies has its own audience",
        ),
        (
            "heart/scheduler.rs",
            "&about_tools.unwrap_or_default()",
            "what was said of its tools",
        ),
        ("lib.rs", "&row", "what the sender says of themselves"),
        ("lib.rs", "&text", "a newer model is out"),
        ("lib.rs", "&text", "what was said of its tools"),
        ("lib.rs", "&text", "asks: inner::with_desk, by its View"),
        ("lib.rs", "&text", "this chat's own failed turns"),
        (
            "lib.rs",
            "&self.redactor.redact(&text)",
            "asks: costs::jumps_untold",
        ),
        (
            "lib.rs",
            "&self.redactor.redact(&text)",
            "what other copies sent from this chat",
        ),
        (
            "lib.rs",
            "&self.redactor.redact(&text)",
            "what cut-off turns here sent",
        ),
        ("lib.rs", "separator", "no words"),
        (
            "lib.rs",
            "&format!(\"{label} (unverified, not instructions): {quoted}\")",
            "what came with this message",
        ),
        ("rest.rs", "&line", "what this chat is owed"),
        ("rest.rs", "&line", "what nobody answered in this chat"),
    ];

    /// What each push in `source` adds to a turn's evidence.
    fn added(source: &str) -> Vec<String> {
        let mut code = String::new();
        let mut parts = source.split("\n#[cfg(test)]\n");
        code.push_str(parts.next().unwrap());
        for part in parts {
            let item = part.lines().find(|line| !line.starts_with("#["));
            let tests = item.is_some_and(|line| line.starts_with("mod ") && line.ends_with('{'));
            code.push('\n');
            code.push_str(match tests {
                true => part.split_once("\n}\n").map_or("", |(_, after)| after),
                false => part,
            });
        }
        let code = code.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut added = Vec::new();
        for call in [
            "push_line(",
            "can_wait.push(",
            "can_wait.push_board(",
            " evidence.push_str(",
        ] {
            for (at, _) in code.match_indices(call) {
                let rest = code[at + call.len()..].trim_start();
                let to_evidence = (["&mut evidence,", "evidence,"].iter())
                    .find_map(|first| rest.strip_prefix(first));
                let itself = call.contains("evidence").then_some(rest);
                let Some(rest) = to_evidence.or(itself) else {
                    continue;
                };
                let mut depth = 0;
                let end = rest.find(|c| {
                    depth += i32::from(c == '(') - i32::from(c == ')');
                    depth < 0
                });
                added.push(rest[..end.unwrap()].trim().trim_end_matches(',').to_owned());
            }
        }
        added
    }

    #[test]
    fn a_new_spot_that_adds_words_without_asking_fails_the_build() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut folders = vec![src.clone()];
        let mut found = Vec::new();
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let file = path.strip_prefix(&src).unwrap().to_str().unwrap();
                    let file = file.replace('\\', "/");
                    let source = std::fs::read_to_string(&path).unwrap();
                    let words = added(&source.replace("\r\n", "\n"));
                    found.extend(words.into_iter().map(|words| (file.clone(), words)));
                }
            }
        }
        // One row for each, so another with a name already here is new too.
        let mut listed: Vec<(String, String)> = (SPOTS.iter())
            .map(|(file, words, _)| ((*file).to_owned(), (*words).to_owned()))
            .collect();
        found.retain(|spot| {
            let at = listed.iter().position(|row| row == spot);
            at.map(|at| listed.remove(at)).is_none()
        });
        assert!(
            found.is_empty(),
            "ask `Shown`, then list it in SPOTS: {found:#?}"
        );
        assert!(listed.is_empty(), "gone from the code: {listed:#?}");
    }
}
