//! Where saved material came from. A source is evidence, never permission. Keep it out of
//! searchable text and tool results (`arc_query` leaves these rows out); the ordinary Arc snapshot
//! carries it beside its record.
//!
//! Beside, because a build from before sources reads a record into a type without them and writes
//! it back without them. A record of a kind it doesn't know it keeps, exports and imports whole.
//!
//! A record without a source, such as every one from before this, has [`Place::Unknown`]. Its body
//! may hint at a place; none is worked out from that afterwards.

use crate::error::Result;
use crate::machine::remembered;
use crate::util::sha256_hex;
use crate::{
    ArcStore, HabitOrigin, KIND_HABITS, KIND_SCHEDULED_TASKS, ScheduledTask, Tx,
    UNIFIED_THREAD_TRANSPORTS,
};
use ouro_core::ToolContext;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub(crate) const SOURCES: &str = "record_sources";

#[derive(Debug, Default, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Place {
    /// A conversation, by its session. One in a terminal is on [`Source::machine`] alone.
    Chat(String),
    /// No reliable evidence, including a missing handoff.
    #[default]
    Unknown,
}

/// The first source survives a copy, even if the copy was made somewhere else.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    #[serde(default, deserialize_with = "known")]
    pub place: Place,
    #[serde(default, deserialize_with = "known")]
    pub tenant: Option<String>,
    /// The confirmed friend whose words these are, or who asked for the task, by id.
    #[serde(default, deserialize_with = "known")]
    pub said_by: Option<String>,
    #[serde(default, deserialize_with = "known")]
    pub at_ms: Option<u64>,
    /// The machine it was saved on.
    #[serde(default, deserialize_with = "known")]
    pub machine: Option<String>,
}

/// What a later build wrote that this one can't read is unknown here, and spoils nothing else.
fn known<'de, D: Deserializer<'de>, T: DeserializeOwned + Default>(
    d: D,
) -> std::result::Result<T, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(d)?).unwrap_or_default())
}

fn text(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.trim().is_empty())
}

impl Source {
    /// A direct session, before any forwarding. A scheduled session needs its saved parent.
    pub fn session(session: &str, at_ms: Option<u64>) -> Self {
        let place = match session.split_once(':').map_or(session, |(kind, _)| kind) {
            // Their own records say, which `Tx::session_source` reads.
            "scheduled" | "habit" => Place::Unknown,
            _ if session.trim().is_empty() => Place::Unknown,
            _ => Place::Chat(session.into()),
        };
        Self {
            place,
            at_ms,
            ..Self::default()
        }
    }

    /// The journal entry `payload`, whoever wrote it.
    pub(crate) fn inbound(payload: &Value, at_ms: u64) -> Self {
        let p = &payload["params"];
        let meta = &p["transport_meta"];
        let mut source = match (text(&p["transport"]), text(&p["conversation_id"])) {
            (Some(transport), Some(chat)) => {
                let mut session = format!("{transport}:{chat}");
                if let Some(thread) = text(&p["thread_id"])
                    && !UNIFIED_THREAD_TRANSPORTS.contains(&transport)
                {
                    session.push('#');
                    session.push_str(thread);
                }
                Self::session(&session, Some(at_ms))
            }
            _ => Self::session(text(&payload["session"]).unwrap_or_default(), Some(at_ms)),
        };
        source.tenant = text(&meta["tenant_id"])
            .or_else(|| text(&meta["tenantId"]))
            .map(str::to_owned);
        source
    }

    /// Whether both were said in one place, by the same person.
    fn agrees_with(&self, other: &Self) -> bool {
        let at_ms = self.at_ms;
        *self
            == Self {
                at_ms,
                ..other.clone()
            }
    }
}

/// A line of a diary or friend file is known by its words, for the files are plain text that git
/// merges, people edit and the agent moves lines between: neither file nor position lasts. Each
/// machine has records of its own, so two that write the same words never disagree over a file.
fn line_key(machine: &str, line: &str) -> String {
    let known_by = format!("{machine}\n{}", line.trim());
    format!("lines/{}", sha256_hex(known_by.as_bytes()))
}

/// A card is known by its folder alone: its track can get another name. Each machine has records
/// of its own, as for a line.
const CARDS: &str = "cards/";

fn card_key(machine: &str, card: &str) -> String {
    format!("{CARDS}{}/{card}", sha256_hex(machine.as_bytes()))
}

// Both a kind (obligations/inner) and an id may contain slashes.
fn record_key(kind: &str, id: &str) -> String {
    format!("{}-{kind}/{id}", kind.len())
}

impl Tx<'_> {
    pub fn put_record_from(
        &self,
        kind: &str,
        id: &str,
        body: &Value,
        source: &Source,
    ) -> Result<u64> {
        let generation = self.put_record(kind, id, body)?;
        // An older build deletes a record and leaves its source, which isn't this one's.
        self.forget_record_source(kind, id)?;
        let source = serde_json::to_value(source)?;
        self.put_record(SOURCES, &record_key(kind, id), &source)?;
        Ok(generation)
    }

    pub(crate) fn forget_record_source(&self, kind: &str, id: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM arc_records WHERE kind = ?1 AND id = ?2",
            rusqlite::params![SOURCES, record_key(kind, id)],
        )?;
        Ok(())
    }

    fn card_places(&self) -> Result<Vec<(String, BTreeSet<Place>)>> {
        let mut stmt = self.conn().prepare(
            "SELECT substr(id, ?2), body FROM arc_records
             WHERE kind = ?1 AND id >= ?3 AND id < ?4",
        )?;
        // `0` is the character after `/`.
        let end = CARDS.replace('/', "0");
        let before = card_key("", "").len() + 1;
        let mut rows = stmt.query(rusqlite::params![SOURCES, before, CARDS, end])?;
        let mut cards = Vec::new();
        while let Some(row) = rows.next()? {
            let places = serde_json::from_slice(row.get_ref(1)?.as_bytes().unwrap_or_default());
            // What a later build wrote is from a place this one doesn't know.
            let places = places.unwrap_or_else(|_| BTreeSet::from([Place::Unknown]));
            cards.push((row.get(0)?, places));
        }
        Ok(cards)
    }

    fn saved_source(&self, kind: &str, id: &str) -> Result<Source> {
        self.source_at(&record_key(kind, id))
    }

    fn source_at(&self, key: &str) -> Result<Source> {
        let kept = self.get_record(SOURCES, key)?;
        let read = kept.and_then(|r| serde_json::from_value(r.body).ok());
        Ok(read.unwrap_or_default())
    }

    /// Where what `session` saves now comes from: for a scheduled run, where its task does, and
    /// for a habit's run, the chat it was asked for in.
    pub fn session_source(&self, session: &str, at_ms: Option<u64>) -> Result<Source> {
        if let Some(id) = session.strip_prefix("scheduled:") {
            return self.saved_source(KIND_SCHEDULED_TASKS, id);
        }
        if let Some(id) = session.strip_prefix("habit:") {
            let habit = self.get_record(KIND_HABITS, id)?;
            let origin = habit.and_then(|habit| HabitOrigin::from_record(&habit.body));
            if let Some(HabitOrigin::Requested { chat, at_ms, .. }) = origin {
                // Not who asked: `said_by` decides who may approve a job in a group, and this is
                // a line in a file that can be edited. Nor the machine, which it doesn't say.
                return Ok(Source::session(&chat, Some(at_ms)));
            }
        }
        let mut source = Source::session(session, at_ms);
        // Not knowing it is no reason to refuse what is being saved.
        source.machine = remembered(self).ok().flatten();
        Ok(source)
    }
}

impl ArcStore {
    pub fn source_for_session(&self, session: &str, at_ms: Option<u64>) -> Result<Source> {
        self.read_transaction(|tx| tx.session_source(session, at_ms))
    }

    /// Where what a tool saves for `ctx` comes from. Not knowing it is no reason to refuse the work.
    pub fn tool_source(&self, ctx: &ToolContext, at_ms: u64) -> Source {
        self.source_for_session(ctx.starting_session(), Some(at_ms))
            .unwrap_or_default()
    }

    /// Keeps that the chat behind `ctx` writes each of `cards`, by folder; other chats may have
    /// written one too. A card that takes over the words of another, which is named beside it, is
    /// from that one's places as well. Not being able to is no reason to refuse the work.
    pub fn keep_card_places(&self, cards: &[(String, Option<String>)], ctx: &ToolContext) {
        if cards.is_empty() {
            return;
        }
        let place = self.tool_source(ctx, 0).place;
        for (card, taken_from) in cards {
            // Each by itself, so that a name that can't be kept loses no other card its place.
            let _ = self.transaction(|tx| {
                let key = card_key(&remembered(tx)?.unwrap_or_default(), card);
                let kept = tx.get_record(SOURCES, &key)?;
                let kept = kept.and_then(|kept| serde_json::from_value(kept.body).ok());
                let kept: BTreeSet<Place> = kept.unwrap_or_default();
                let mut places = kept.clone();
                places.insert(place.clone());
                if let Some(from) = taken_from {
                    let all = tx.card_places()?.into_iter();
                    places.extend(all.filter(|(card, _)| card == from).flat_map(|(_, at)| at));
                }
                if places != kept {
                    tx.put_record(SOURCES, &key, &serde_json::to_value(places)?)?;
                }
                Ok(())
            });
        }
    }

    /// Each card's folder with places it was written from, as far as this machine knows: what
    /// another program wrote on it isn't there. A card is there once for each machine.
    pub fn card_places(&self) -> Result<Vec<(String, BTreeSet<Place>)>> {
        self.read_transaction(|tx| tx.card_places())
    }

    pub fn record_source(&self, kind: &str, id: &str) -> Result<Source> {
        self.read_transaction(|tx| tx.saved_source(kind, id))
    }

    /// Notes that `friend` asked for task `id`, when nothing says who did.
    pub fn task_asked_by(&self, id: &str, friend: &str) -> Result<()> {
        self.transaction(|tx| {
            let mut source = tx.saved_source(KIND_SCHEDULED_TASKS, id)?;
            if source.said_by.is_none() && tx.get_record(KIND_SCHEDULED_TASKS, id)?.is_some() {
                source.said_by = Some(friend.into());
                tx.forget_record_source(KIND_SCHEDULED_TASKS, id)?;
                let source = serde_json::to_value(source)?;
                tx.put_record(SOURCES, &record_key(KIND_SCHEDULED_TASKS, id), &source)?;
            }
            Ok(())
        })
    }

    /// Keeps where each line of `text`, about to be written on this machine, comes from. Called
    /// before the text is saved, so that no line is ever there with its source lost on the way.
    /// The same words from two places are from neither for certain.
    pub fn keep_line_sources(&self, text: &str, source: &Source) -> Result<()> {
        let value = serde_json::to_value(source)?;
        let unknown = serde_json::to_value(Source::default())?;
        self.transaction(|tx| {
            let Some(machine) = remembered(tx)? else {
                return Ok(());
            };
            for line in text.lines().filter(|l| !l.trim().is_empty()) {
                let key = line_key(&machine, line);
                match tx.get_record(SOURCES, &key)? {
                    None => tx.put_record(SOURCES, &key, &value)?,
                    Some(kept) => {
                        let known = serde_json::from_value::<Source>(kept.body);
                        if known.is_ok_and(|known| known.agrees_with(source)) {
                            continue;
                        }
                        tx.cas_update(SOURCES, &key, kept.generation, &unknown)?
                    }
                };
            }
            Ok(())
        })
    }

    /// The lines of the diary and the notes in `bundle_root`, each trimmed, with the place this
    /// machine wrote it from: `None` when that can't be read.
    pub fn line_places(&self, bundle_root: &Path) -> Result<Vec<(String, Option<Place>)>> {
        self.read_transaction(|tx| {
            let machine = remembered(tx)?;
            let lines = crate::fts::desk_lines(bundle_root).into_iter();
            let placed = lines.map(|line| {
                let place = match &machine {
                    Some(machine) => {
                        let source = tx.source_at(&line_key(machine, &line));
                        source.ok().map(|source| source.place)
                    }
                    None => Some(Place::Unknown),
                };
                (line, place)
            });
            Ok(placed.collect())
        })
    }

    /// Where `line` comes from, if this machine wrote it. `lines` is every line now in the diary
    /// and notes: words there twice may also be from before this was kept, from another machine or
    /// from somebody's own edit, so nobody can say which of them the kept source is for.
    pub fn line_source<'a>(
        &self,
        line: &str,
        lines: impl IntoIterator<Item = &'a str>,
    ) -> Result<Source> {
        let same = lines.into_iter().filter(|l| l.trim() == line.trim());
        // unseen: it only counts whether the line is there once, and no text is shortened
        if same.take(2).count() != 1 {
            return Ok(Source::default());
        }
        self.read_transaction(|tx| match remembered(tx)? {
            Some(machine) => tx.source_at(&line_key(&machine, line)),
            None => Ok(Source::default()),
        })
    }

    /// An old peer's task may arrive before the note with its source. Do not rewrite the
    /// schedule, or attach a different task's source when an id has been reused. `source` is kept
    /// as it came, so what a later build wrote in it goes on to the next copy.
    pub fn learn_task_source(&self, task: &ScheduledTask, source: &Value) -> Result<()> {
        let key = record_key(KIND_SCHEDULED_TASKS, &task.id);
        if self.get_record(SOURCES, &key)?.is_some() {
            return Ok(());
        }
        self.transaction(|tx| {
            let Some(local) = tx.get_record(KIND_SCHEDULED_TASKS, &task.id)? else {
                return Ok(());
            };
            if local.body["created_at_ms"].as_u64() == task.created_at_ms
                && local.body["created_by_session"].as_str() == task.created_by_session.as_deref()
                && tx.get_record(SOURCES, &key)?.is_none()
            {
                tx.put_record(SOURCES, &key, source)?;
            }
            Ok(())
        })
    }

    /// Only sources for tasks actually going into this copy's note, in one indexed lookup.
    pub fn task_sources(&self, tasks: &[ScheduledTask]) -> Result<BTreeMap<String, Value>> {
        let ids: Vec<_> = tasks.iter().map(|t| &t.id).collect();
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT t.value, s.body FROM json_each(?1) t CROSS JOIN arc_records s
                 WHERE s.kind = ?2 AND s.id = ?3 || t.value",
            )?;
            let mut rows = stmt.query(rusqlite::params![
                serde_json::to_string(&ids)?,
                SOURCES,
                record_key(KIND_SCHEDULED_TASKS, "")
            ])?;
            let mut sources = BTreeMap::new();
            while let Some(row) = rows.next()? {
                // One that can't be read is unknown to the other copies too, and holds nothing up.
                let body = row.get_ref(1)?.as_bytes().unwrap_or_default();
                if let Ok(source) = serde_json::from_slice(body) {
                    sources.insert(row.get(0)?, source);
                }
            }
            Ok(sources)
        })
    }
}
