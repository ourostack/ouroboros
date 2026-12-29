//! The host owns the logical send. This book owns the individual BlueBubbles posts.
//! Never hold a SQLite transaction across HTTP: the reservation must survive a kill.

use crate::api::{BlueBubblesApi, ReplyTarget};
use crate::format::Bubble;
use ouro_sense_sdk::{DeliveryReceipt, OutboundParams, RpcError, code, now_ms};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::error::Error;
use std::fs::File;
use std::path::Path;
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

fn permanent(guid: &str) -> bool {
    !guid.trim().is_empty() && guid.trim() == guid && !guid.starts_with("ouro:")
}

/// A chat row's text without the mark Messages puts where each attachment sits.
fn words(text: &str) -> String {
    text.replace('\u{fffc}', "")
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

    /// Each file in this part: its name, size and digest.
    fn files(&self) -> Vec<(&str, u64, &str)> {
        match self {
            Self::File {
                name,
                bytes,
                digest,
                ..
            } => vec![(name, *bytes, digest)],
            Self::Text { .. } => vec![],
            Self::Together { files, .. } => files.iter().flat_map(Self::files).collect(),
        }
    }

    fn text(&self) -> &str {
        match self {
            Self::File { .. } => "",
            Self::Text { bubble, .. } | Self::Together { bubble, .. } => &bubble.text,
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
        let (api, p) = (delivery.api, delivery.p);
        let reply = delivery.reply_to.as_ref().map(ReplyTarget::guid);
        let unknown = || uncertain(&format!("could not identify {} in the chat", self.label()));
        let left = || {
            deadline
                .checked_duration_since(Instant::now())
                .filter(|t| !t.is_zero())
                .ok_or_else(unknown)
        };
        let rows = api
            .recovery_rows(&p.conversation_id, since, left()?)
            .map_err(|_| unknown())?;
        let mut found = None;
        let until = until.min(now_ms());
        for row in &rows {
            // Missing or malformed evidence cannot rule out a second matching message.
            if !row["isFromMe"].as_bool().ok_or_else(unknown)? {
                continue;
            }
            let at = row["dateCreated"].as_u64().ok_or_else(unknown)?;
            if !(since..=until).contains(&at) {
                continue;
            }
            if ["associatedMessageGuid", "threadOriginatorGuid", "text"]
                .iter()
                .any(|&field| !row[field].is_null() && !row[field].is_string())
                || ["dateRetracted", "dateEdited"]
                    .iter()
                    .any(|&field| !row[field].is_null() && !row[field].is_u64())
            {
                return Err(unknown());
            }
            if !row["chatGuid"].is_null() && row["chatGuid"] != p.conversation_id
                || !row["chats"].is_null()
                    && !row["chats"].as_array().is_some_and(|chats| {
                        !chats.is_empty() && chats.iter().all(|c| c["guid"] == p.conversation_id)
                    })
            {
                return Err(uncertain(
                    "the chat address could not be verified; check the current conversation_id",
                ));
            }
            if !row["associatedMessageGuid"].is_null()
                || !row["dateRetracted"].is_null()
                || !row["dateEdited"].is_null()
                || row["threadOriginatorGuid"] != serde_json::json!(reply)
            {
                continue;
            }
            let attachments = row["attachments"].as_array().ok_or_else(unknown)?;
            if (attachments.is_empty() && !row["text"].is_string())
                || attachments.iter().any(|a| {
                    !a["transferName"].is_string()
                        || !a["totalBytes"].is_u64()
                        || a["guid"].as_str().is_none_or(|s| s.trim().is_empty())
                })
            {
                return Err(unknown());
            }
            let mut wanted = self.files();
            let mut held: Vec<(&str, u64)> = attachments
                .iter()
                .filter_map(|a| Some((a["transferName"].as_str()?, a["totalBytes"].as_u64()?)))
                .collect();
            wanted.sort_unstable();
            held.sort_unstable();
            let same_text = match self {
                Self::Text { bubble, .. } => row["text"] == bubble.text,
                _ => words(row["text"].as_str().unwrap_or_default()) == words(self.text()),
            };
            if !same_text || !held.into_iter().eq(wanted.iter().map(|f| (f.0, f.1))) {
                continue;
            }
            let guid = row["guid"]
                .as_str()
                .filter(|g| permanent(g))
                .ok_or_else(unknown)?;
            if found.is_some()
                || row["error"] != 0
                || row["isSent"] != true
                || !row["tempGuid"].is_null()
                    && row["tempGuid"] != self.temp_guid(&p.idempotency_key)
            {
                return Err(unknown());
            }
            found = Some((guid, attachments));
        }
        let (guid, attachments) = found.ok_or_else(unknown)?;
        let mut digests = Vec::new();
        for file in attachments {
            let blob = file["guid"].as_str().ok_or_else(unknown)?;
            let bytes = file["totalBytes"].as_u64().ok_or_else(unknown)?;
            let data = api
                .download(blob, bytes, Some(left()?))
                .map_err(|_| unknown())?;
            digests.push(hash(&data));
        }
        let mut wanted: Vec<_> = self.files().into_iter().map(|f| f.2).collect();
        wanted.sort_unstable();
        digests.sort_unstable();
        if digests != wanted {
            return Err(unknown());
        }
        left()?;
        Ok(guid.into())
    }
}

pub(super) struct Book {
    db: Connection,
    // The SDK serializes requests. A replacement process must not race its predecessor.
    _owner: Option<File>,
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
        Ok(Self { db, _owner: owner })
    }

    #[cfg(test)]
    pub fn durability(&self) -> (String, i64) {
        let journal = self
            .db
            .pragma_query_value(None, "journal_mode", |r| r.get(0));
        let synchronous = self
            .db
            .pragma_query_value(None, "synchronous", |r| r.get(0));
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
        let saved = self
            .db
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
        let (plan, receipt) = match saved {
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
            reply_to: None,
            receipt: None,
        };
        if let Some(saved) = receipt {
            if saved.proof != delivery.validate(&saved.receipt)? {
                return Err(uncertain("the saved delivery record changed"));
            }
            delivery.receipt = Some(saved.receipt);
        }
        Ok(delivery)
    }
}

pub(super) struct Delivery<'a> {
    db: &'a Connection,
    api: &'a BlueBubblesApi,
    p: &'a OutboundParams,
    key: String,
    request: String,
    plan: Option<String>,
    pub reply_to: Option<ReplyTarget>,
    pub receipt: Option<DeliveryReceipt>,
}

impl Delivery<'_> {
    // Reconstruct the receipt in wire order. The message with the first text is primary, or
    // the first file for a file-only send. Do not need the original files after completion.
    fn validate(&self, receipt: &DeliveryReceipt) -> Result<String, RpcError> {
        let invalid = || uncertain("the saved receipt and its parts disagree");
        let mut stmt = self
            .db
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
                || receipt.delivered_at < since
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
        let plan: String = self
            .db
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
            self.reply_to = self
                .api
                .reply_target(&self.p.conversation_id, asked)
                .map_err(|e| {
                    if self.plan.is_some() {
                        uncertain("could not verify the original reply target")
                    } else {
                        e
                    }
                })?;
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

    /// Lets the next `prepare` replace a plan of which nothing was sent.
    pub fn replan(&mut self) {
        self.plan = None;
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
        let tx = self.db.unchecked_transaction().map_err(storage)?;
        for old in [
            "DELETE FROM parts WHERE key=?1",
            "DELETE FROM sends WHERE key=?1",
        ] {
            tx.execute(old, [&self.key]).map_err(storage)?;
        }
        tx.execute(
            "INSERT INTO sends(key,request,plan) VALUES(?1,?2,?3)",
            params![self.key, self.request, plan],
        )
        .map_err(storage)?;
        for (slot, part) in parts.iter().enumerate() {
            // No key or slot here: two indistinguishable interrupted sends compete for one row.
            let content = match part {
                Part::Text { bubble, .. } => bubble.text.clone(),
                Part::File { digest, .. } => digest.clone(),
                Part::Together { .. } => fingerprint((part.files(), part.text()))?,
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

    pub fn deliver(
        &self,
        slot: usize,
        part: &Part,
        deadline: Instant,
        post: Option<impl FnOnce(&str) -> Result<String, RpcError>>,
    ) -> Result<String, RpcError> {
        let (since, until, guid, identity) = self
            .db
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
            let ambiguous: bool = self
                .db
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
            let until = since.saturating_add(self.api.timeout().as_millis() as u64);
            let reserved = self.db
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
        self.db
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
        let mut stmt = self
            .db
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
        self.db
            .execute(
                "UPDATE parts SET since=NULL,until_ms=NULL,guid=NULL WHERE key=?1 AND slot=?2",
                params![self.key, slot],
            )
            .map_err(storage)?;
        Ok(())
    }

    pub fn finish(&self, receipt: DeliveryReceipt) -> Result<DeliveryReceipt, RpcError> {
        let saved = SavedReceipt {
            proof: self.validate(&receipt)?,
            receipt,
        };
        let updated = self
            .db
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
