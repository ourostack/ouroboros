//! The host owns the logical send. This book owns the individual BlueBubbles posts.
//! Never hold a SQLite transaction across HTTP: the reservation must survive a kill.

use crate::api::{BlueBubblesApi, ReplyTarget, has_delivery_evidence, post_budget, safe_name};
use crate::format::Bubble;
use crate::outbound::lock;
use crate::sent_row::{Content, Sought};
use ouro_sense_sdk::{DeliveryReceipt, OutboundParams, RpcError, code, now_ms};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::collections::HashSet;
use std::error::Error;
use std::fs::File;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(super) fn uncertain(why: &str) -> RpcError {
    RpcError::new(
        code::UNCONFIRMED,
        format!("iMessage delivery is uncertain: {why}. Check the chat before sending again"),
    )
}

pub(super) fn storage(error: impl std::fmt::Display) -> RpcError {
    uncertain(&format!("could not record or read send progress ({error})"))
}

pub(super) fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn fingerprint(value: impl Serialize) -> Result<String, RpcError> {
    Ok(hash(&serde_json::to_vec(&value).map_err(storage)?))
}

pub(super) fn permanent(guid: &str) -> bool {
    !guid.trim().is_empty() && guid.trim() == guid && !guid.starts_with("ouro:")
}

#[derive(Clone, Serialize)]
pub(super) enum Part {
    File {
        index: usize,
        name: String,
        bytes: u64,
        digest: String,
    },
    Text {
        index: usize,
        bubble: Bubble,
    },
    /// Files and the text under them, sent as one iMessage. Sent apart, the text can wait
    /// minutes behind Messages' own work on the files (#4706).
    Together {
        files: Vec<Part>,
        bubble: Bubble,
    },
}

impl Part {
    /// The same parts with the files and the first text as one, if they can go that way.
    /// BlueBubbles drops bold and the like from such a message, so styled text stays apart.
    pub fn together(parts: &[Part]) -> Option<Vec<Part>> {
        let at = parts.iter().position(|p| matches!(p, Self::Text { .. }))?;
        let (files, texts) = parts.split_at(at);
        match texts {
            [Self::Text { bubble, .. }, rest @ ..]
                if !files.is_empty()
                    && bubble.formatting.is_empty()
                    && !bubble.text.trim().is_empty() =>
            {
                let one = Self::Together {
                    files: files.to_vec(),
                    bubble: bubble.clone(),
                };
                Some(std::iter::once(one).chain(rest.iter().cloned()).collect())
            }
            _ => None,
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::File { index, .. } => format!("file {}", index + 1),
            Self::Text { index, .. } => format!("text {}", index + 1),
            Self::Together { files, .. } => {
                let files: Vec<_> = files.iter().map(Part::label).collect();
                format!("{} with text 1", files.join(", "))
            }
        }
    }

    fn temp_guid(&self, key: &str) -> String {
        match self {
            Self::File { index, .. } => format!("ouro:att:{key}:{index}"),
            Self::Text { index, .. } => format!("ouro:{key}:{index}"),
            Self::Together { .. } => format!("ouro:all:{key}"),
        }
    }

    fn matching_guid(
        &self,
        delivery: &Delivery<'_>,
        since: u64,
        until: u64,
        deadline: Instant,
    ) -> Result<String, RpcError> {
        let label = self.label();
        let row = Sought {
            label: &label,
            chat: &delivery.p.conversation_id,
            reply: delivery.reply_to.as_ref().map(ReplyTarget::guid),
            content: &self.content(),
            temp: &self.temp_guid(&delivery.p.idempotency_key),
            since,
            until,
        }
        .find(delivery.api, deadline)?;
        row["guid"]
            .as_str()
            .filter(|_| has_delivery_evidence(&row))
            .map(Into::into)
            .ok_or_else(|| uncertain(&format!("could not identify {label} in the chat")))
    }

    /// How long after a post is reserved its message can still be made. Files sent with their
    /// text are first given to BlueBubbles, which can take as long as the send itself may.
    fn window(&self, timeout: Duration) -> Duration {
        match self {
            Self::File { .. } | Self::Text { .. } => timeout,
            Self::Together { files, .. } => timeout + post_budget(files.len()),
        }
    }

    /// What the message holds in Messages, with each file under the name BlueBubbles gives it.
    pub(super) fn content(&self) -> Content {
        match self {
            Self::File {
                name,
                bytes,
                digest,
                ..
            } => Content::File {
                name: safe_name(name),
                bytes: *bytes,
                digest: digest.clone(),
            },
            Self::Text { bubble, .. } => Content::text(&bubble.text),
            Self::Together { files, bubble } => {
                let files = files.iter().filter_map(|file| match file {
                    Self::File {
                        name,
                        bytes,
                        digest,
                        ..
                    } => Some((safe_name(name), *bytes, digest.clone())),
                    _ => None,
                });
                Content::together(files.collect(), &bubble.text)
            }
        }
    }
}

/// The plan of a send whose target could not be looked up. A real one is a digest, never empty.
const NOT_STARTED: &str = "";

pub(super) struct Book {
    // Held for one step at a time, never across a post, so chats don't wait for each other. The
    // SDK keeps one chat's requests in order. A replacement process must not race its predecessor.
    db: Mutex<Connection>,
    _owner: Option<Owner>,
}

/// The lock that makes one process the book's owner, freed when dropped. Closing the file isn't
/// enough: a program being started holds a copy until it runs.
struct Owner(File);

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[derive(Deserialize, Serialize)]
struct SavedReceipt {
    #[serde(flatten)]
    receipt: DeliveryReceipt,
    proof: String,
}

impl Book {
    pub fn open(dir: Option<&Path>) -> Result<Self, Box<dyn Error>> {
        let (db, owner) = if let Some(dir) = dir {
            std::fs::create_dir_all(dir)?;
            let owner = File::options()
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join("deliveries.lock"))?;
            owner.try_lock()?;
            let owner = Owner(owner);
            (Connection::open(dir.join("deliveries.db"))?, Some(owner))
        } else {
            (Connection::open_in_memory()?, None)
        };
        db.busy_timeout(Duration::ZERO)?;
        // Each commit is still flushed before the post it guards. A write-ahead log usually does
        // that with one flush where a rollback journal takes several, and one transaction makes
        // a new log's tables together. On a slow disk they held a first text for seconds (#3691).
        db.execute_batch(
            "PRAGMA synchronous = FULL;
             PRAGMA journal_mode = WAL;
             BEGIN;
             CREATE TABLE IF NOT EXISTS sends (
               key TEXT PRIMARY KEY, request TEXT NOT NULL, plan TEXT NOT NULL, receipt TEXT
             );
             CREATE TABLE IF NOT EXISTS parts (
               key TEXT NOT NULL, slot INTEGER NOT NULL, content TEXT NOT NULL,
               since INTEGER, until_ms INTEGER, guid TEXT, PRIMARY KEY(key, slot),
               CHECK ((since IS NULL AND until_ms IS NULL AND guid IS NULL)
                      OR (since IS NOT NULL AND until_ms IS NOT NULL AND until_ms >= since))
             );
             CREATE INDEX IF NOT EXISTS claimed ON parts(guid);
             CREATE INDEX IF NOT EXISTS pending ON parts(content) WHERE since IS NOT NULL AND guid IS NULL;
             COMMIT;"
        )?;
        Ok(Self {
            db: Mutex::new(db),
            _owner: owner,
        })
    }

    #[cfg(test)]
    pub fn durability(&self) -> (String, i64) {
        let db = lock(&self.db);
        let journal = db.pragma_query_value(None, "journal_mode", |r| r.get(0));
        let synchronous = db.pragma_query_value(None, "synchronous", |r| r.get(0));
        (journal.unwrap(), synchronous.unwrap())
    }

    pub fn lookup<'a>(
        &'a self,
        api: &'a BlueBubblesApi,
        p: &'a OutboundParams,
        recovering: bool,
    ) -> Result<Delivery<'a>, RpcError> {
        let key = hash(p.idempotency_key.as_bytes());
        // Nonce and sequence change on every connection. Nothing else may change.
        let mut payload = serde_json::to_value(p).map_err(storage)?;
        if let Value::Object(map) = &mut payload {
            map.remove("nonce");
            map.remove("seq");
        }
        let request = fingerprint((api.server(), payload))?;
        let saved = lock(&self.db)
            .query_row(
                "SELECT request, plan, receipt FROM sends WHERE key=?1",
                [&key],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(storage)?;
        let mut not_started = false;
        let (plan, receipt) = match saved {
            Some((asked, _, None))
                if asked != request && !recovering && self.forget_unsent(&key)? =>
            {
                (None, None)
            }
            Some((asked, plan, None)) if asked == request && plan == NOT_STARTED => {
                not_started = true;
                (None, None)
            }
            Some((asked, plan, receipt)) if asked == request => (
                Some(plan),
                receipt
                    .map(|s| serde_json::from_str::<SavedReceipt>(&s))
                    .transpose()
                    .map_err(storage)?,
            ),
            Some(_) => return Err(uncertain("the message changed under the same key")),
            None if recovering => return Err(uncertain("no local record of the interrupted send")),
            None => (None, None),
        };
        let mut delivery = Delivery {
            db: &self.db,
            api,
            p,
            key,
            request,
            plan,
            not_started,
            reply_to: None,
            receipt: None,
            in_doubt: Cell::new(false),
        };
        if let Some(saved) = receipt {
            if saved.proof != delivery.validate(&saved.receipt)? {
                return Err(uncertain("the saved delivery record changed"));
            }
            delivery.receipt = Some(saved.receipt);
        }
        Ok(delivery)
    }

    /// Drops the record of a send of which no part went or may have, so its key can carry other
    /// words: a reply that was refused is written anew. Returns whether it did.
    fn forget_unsent(&self, key: &str) -> Result<bool, RpcError> {
        let db = lock(&self.db);
        let tx = db.unchecked_transaction().map_err(storage)?;
        let forgot = tx
            .execute(
                "DELETE FROM sends WHERE key=?1 AND receipt IS NULL AND NOT EXISTS \
                 (SELECT 1 FROM parts WHERE parts.key=?1 AND since IS NOT NULL)",
                [key],
            )
            .map_err(storage)?;
        if forgot == 1 {
            tx.execute("DELETE FROM parts WHERE key=?1", [key])
                .map_err(storage)?;
        }
        tx.commit().map_err(storage)?;
        Ok(forgot == 1)
    }
}

pub(super) struct Delivery<'a> {
    db: &'a Mutex<Connection>,
    api: &'a BlueBubblesApi,
    p: &'a OutboundParams,
    key: String,
    request: String,
    plan: Option<String>,
    /// Saved, but its target was never looked up, so no part was posted.
    pub not_started: bool,
    pub reply_to: Option<ReplyTarget>,
    pub receipt: Option<DeliveryReceipt>,
    /// Accepted, but not known to have arrived.
    pub in_doubt: Cell<bool>,
}

impl Delivery<'_> {
    // Reconstruct the receipt in wire order. The message with the first text is primary, or
    // the first file for a file-only send. Do not need the original files after completion.
    fn validate(&self, receipt: &DeliveryReceipt) -> Result<String, RpcError> {
        let invalid = || uncertain("the saved receipt and its parts disagree");
        let db = lock(self.db);
        let mut stmt = db
            .prepare(
                "SELECT slot,guid,since,until_ms,content FROM parts WHERE key=?1 ORDER BY slot",
            )
            .map_err(storage)?;
        let mut rows = stmt.query([&self.key]).map_err(storage)?;
        let mut ids = Vec::new();
        let mut facts = Vec::new();
        let mut distinct = HashSet::new();
        while let Some(row) = rows.next().map_err(storage)? {
            let slot: usize = row.get(0).map_err(storage)?;
            let guid: String = row.get(1).map_err(storage)?;
            let since: u64 = row.get(2).map_err(storage)?;
            let until: u64 = row.get(3).map_err(storage)?;
            let content: String = row.get(4).map_err(storage)?;
            if slot != ids.len()
                || !permanent(&guid)
                || !distinct.insert(guid.clone())
                || since == 0
                || until < since
                || (receipt.delivered_at < since
                    && receipt.delivered_at != ouro_sense_sdk::DELIVERY_UNCONFIRMED)
            {
                return Err(invalid());
            }
            facts.push((content, since, until));
            ids.push(guid);
        }
        let files = self
            .p
            .attachments
            .iter()
            .filter(|a| a.path.as_deref().is_some_and(|s| !s.trim().is_empty()))
            .count();
        // Files sent with their text share its message, which comes first.
        let primary = if ids.first() == Some(&receipt.external_message_id) {
            0
        } else {
            files
        };
        if primary >= ids.len() || ids.len() != receipt.other_message_ids.len() + 1 {
            return Err(invalid());
        }
        if ids.remove(primary) != receipt.external_message_id || ids != receipt.other_message_ids {
            return Err(invalid());
        }
        let plan: String = db
            .query_row("SELECT plan FROM sends WHERE key=?1", [&self.key], |r| {
                r.get(0)
            })
            .map_err(storage)?;
        fingerprint((&self.request, plan, facts, receipt))
    }

    fn resolve_reply(&mut self) -> Result<(), RpcError> {
        // Keep the caller's original request for receipt replay, but bind every part,
        // including recovery after a restart, to the same full message ID.
        let asked = self.p.in_reply_to.as_deref();
        if self.reply_to.is_none() {
            self.reply_to = match self.api.reply_target(&self.p.conversation_id, asked) {
                Ok(target) => target,
                Err(_) if self.plan.is_some() => {
                    return Err(uncertain("could not verify the original reply target"));
                }
                Err(e) => {
                    if e.code == code::RETRYABLE {
                        self.save_not_started()?;
                    }
                    return Err(e);
                }
            };
        }
        Ok(())
    }

    fn plan_of(&self, parts: &[Part]) -> Result<String, RpcError> {
        let reply = self.reply_to.as_ref().map(ReplyTarget::guid);
        if reply == self.p.in_reply_to.as_deref() {
            fingerprint(parts)
        } else {
            fingerprint((parts, reply))
        }
    }

    /// Whether this send already set out as `parts`, or nothing when it hasn't set out.
    pub fn planned_as(&mut self, parts: &[Part]) -> Result<Option<bool>, RpcError> {
        self.resolve_reply()?;
        let plan = self.plan_of(parts)?;
        Ok(self.plan.as_ref().map(|saved| *saved == plan))
    }

    /// Lets the next `prepare` replace a plan of which nothing was sent. Saved first, so a
    /// restart in between still knows that nothing was.
    pub fn replan(&mut self) -> Result<(), RpcError> {
        let db = lock(self.db);
        let tx = db.unchecked_transaction().map_err(storage)?;
        tx.execute("DELETE FROM parts WHERE key=?1", [&self.key])
            .map_err(storage)?;
        tx.execute(
            "UPDATE sends SET plan=?2 WHERE key=?1",
            params![self.key, NOT_STARTED],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)?;
        self.plan = None;
        Ok(())
    }

    pub fn prepare(&mut self, parts: &[Part]) -> Result<(), RpcError> {
        self.resolve_reply()?;
        let reply = self.reply_to.as_ref().map(ReplyTarget::guid);
        let plan = self.plan_of(parts)?;
        if let Some(saved) = &self.plan {
            return if saved == &plan {
                Ok(())
            } else {
                Err(uncertain(
                    "the reply target, files or rendered parts changed",
                ))
            };
        }
        let db = lock(self.db);
        let tx = db.unchecked_transaction().map_err(storage)?;
        let saved = tx
            .execute(
                "INSERT INTO sends(key,request,plan) VALUES(?1,?2,?3)
                 ON CONFLICT(key) DO UPDATE SET plan=excluded.plan
                 WHERE plan=?4 AND request=excluded.request",
                params![self.key, self.request, plan, NOT_STARTED],
            )
            .map_err(storage)?;
        if saved != 1 {
            return Err(uncertain("the send was already recorded"));
        }
        for (slot, part) in parts.iter().enumerate() {
            // No key or slot here: two indistinguishable interrupted sends compete for one row.
            let content = match part {
                Part::Text { bubble, .. } => bubble.text.clone(),
                Part::File { digest, .. } => digest.clone(),
                Part::Together { .. } => fingerprint(part.content())?,
            };
            let identity = fingerprint((&self.p.conversation_id, reply, content))?;
            tx.execute(
                "INSERT INTO parts(key,slot,content) VALUES(?1,?2,?3)",
                params![self.key, slot, identity],
            )
            .map_err(storage)?;
        }
        tx.commit().map_err(storage)
    }

    /// After a restart the host asks with a recovery request, which sends only what the book
    /// knows. A real plan is saved before the first post, so this record proves there was none.
    fn save_not_started(&self) -> Result<(), RpcError> {
        lock(self.db)
            .execute(
                "INSERT INTO sends(key,request,plan) VALUES(?1,?2,?3) ON CONFLICT(key) DO NOTHING",
                params![self.key, self.request, NOT_STARTED],
            )
            .map_err(storage)?;
        Ok(())
    }

    pub fn deliver(
        &self,
        slot: usize,
        part: &Part,
        deadline: Instant,
        post: Option<impl FnOnce(&str) -> Result<String, RpcError>>,
    ) -> Result<String, RpcError> {
        let (since, until, guid, identity) = lock(self.db)
            .query_row(
                "SELECT since,until_ms,guid,content FROM parts WHERE key=?1 AND slot=?2",
                params![self.key, slot],
                |r| {
                    Ok((
                        r.get::<_, Option<u64>>(0)?,
                        r.get::<_, Option<u64>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .map_err(storage)?;
        if let Some(guid) = guid {
            if !permanent(&guid) {
                return Err(uncertain("the stored message ID is invalid"));
            }
            return Ok(guid);
        }
        let guid = if let Some(since) = since {
            let until = until.ok_or_else(|| uncertain("the send window is missing"))?;
            let guid = part.matching_guid(self, since, until, deadline)?;
            let ambiguous: bool = lock(self.db)
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM parts WHERE guid=?1)
                    OR EXISTS(SELECT 1 FROM parts WHERE content=?2 AND key<>?3 AND since IS NOT NULL
                              AND guid IS NULL AND since<=?4 AND until_ms>=?5)",
                    params![guid, identity, self.key, until, since],
                    |r| r.get(0),
                )
                .map_err(storage)?;
            if ambiguous {
                return Err(uncertain("another send could own this message"));
            }
            guid
        } else {
            let Some(post) = post else {
                return Err(uncertain(&format!("no pending post for {}", part.label())));
            };
            // A later identical message on another device is not evidence for this request.
            let since = now_ms();
            let until = since.saturating_add(part.window(self.api.timeout()).as_millis() as u64);
            let reserved = lock(self.db)
                .execute(
                    "UPDATE parts SET since=?3,until_ms=?4 WHERE key=?1 AND slot=?2 AND since IS NULL AND guid IS NULL",
                    params![self.key, slot, since, until],
                )
                .map_err(storage)?;
            if reserved != 1 {
                return Err(uncertain("could not reserve the next part"));
            }
            let temp = part.temp_guid(&self.p.idempotency_key);
            match post(&temp) {
                Ok(guid) if permanent(&guid) => guid,
                Ok(_) => return Err(uncertain("BlueBubbles gave no permanent message ID")),
                Err(error) => {
                    if error.data.as_ref().is_some_and(|v| v["not_sent"] == true) {
                        self.failed(slot)?;
                    }
                    return Err(error);
                }
            }
        };
        lock(self.db)
            .execute(
                "UPDATE parts SET guid=?3 WHERE key=?1 AND slot=?2",
                params![self.key, slot, guid],
            )
            .map_err(storage)?;
        Ok(guid)
    }

    /// The parts that went out, and whether any other may have. An earlier try can have sent a
    /// later part, so the part being sent now says nothing about the rest.
    pub fn progress(&self) -> Result<(Vec<usize>, bool), RpcError> {
        let db = lock(self.db);
        let mut stmt = db
            .prepare(
                "SELECT slot, guid IS NOT NULL FROM parts WHERE key=?1 AND since IS NOT NULL ORDER BY slot",
            )
            .map_err(storage)?;
        let mut rows = stmt.query([&self.key]).map_err(storage)?;
        let (mut went, mut unsure) = (Vec::new(), false);
        while let Some(row) = rows.next().map_err(storage)? {
            if row.get(1).map_err(storage)? {
                went.push(row.get(0).map_err(storage)?);
            } else {
                unsure = true;
            }
        }
        Ok((went, unsure))
    }

    pub fn failed(&self, slot: usize) -> Result<(), RpcError> {
        lock(self.db)
            .execute(
                "UPDATE parts SET since=NULL,until_ms=NULL,guid=NULL WHERE key=?1 AND slot=?2",
                params![self.key, slot],
            )
            .map_err(storage)?;
        Ok(())
    }

    pub fn finish(&self, mut receipt: DeliveryReceipt) -> Result<DeliveryReceipt, RpcError> {
        if self.in_doubt.get() {
            receipt.delivered_at = ouro_sense_sdk::DELIVERY_UNCONFIRMED;
        }
        let saved = SavedReceipt {
            proof: self.validate(&receipt)?,
            receipt,
        };
        let updated = lock(self.db)
            .execute(
                "UPDATE sends SET receipt=?2 WHERE key=?1 AND receipt IS NULL",
                params![self.key, serde_json::to_string(&saved).map_err(storage)?],
            )
            .map_err(storage)?;
        if updated != 1 {
            return Err(uncertain("could not save the final receipt"));
        }
        Ok(saved.receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::{Book, Part};
    use crate::format::Bubble;
    use std::time::Duration;

    #[test]
    fn files_sent_with_their_text_can_arrive_after_the_time_it_takes_to_hand_them_over() {
        let file = |index| Part::File {
            index,
            name: "map.png".into(),
            bytes: 1,
            digest: String::new(),
        };
        let bubble = Bubble {
            text: "Both maps".into(),
            formatting: vec![],
        };
        let apart = [file(0), file(1), Part::Text { index: 0, bubble }];
        let timeout = Duration::from_secs(15);
        for part in &apart {
            assert_eq!(part.window(timeout), timeout);
        }
        // Each file adds the 10 s it may take to post.
        let one = Part::together(&apart).unwrap();
        assert_eq!(one[0].window(timeout), Duration::from_secs(35));
    }

    #[test]
    fn a_dropped_book_opens_again_while_a_starting_program_still_has_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let book = Book::open(Some(dir.path())).unwrap();
        assert!(Book::open(Some(dir.path())).is_err(), "it has one owner");
        let copy = book._owner.as_ref().unwrap().0.try_clone().unwrap();
        drop(book);
        assert!(Book::open(Some(dir.path())).is_ok());
        drop(copy);
    }
}
