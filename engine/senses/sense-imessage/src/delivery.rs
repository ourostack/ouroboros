//! The host owns the logical send. This book owns the individual BlueBubbles posts.
//! Never hold a SQLite transaction across HTTP: the reservation must survive a kill.

use crate::api::BlueBubblesApi;
use crate::format::Bubble;
use ouro_sense_sdk::{DeliveryReceipt, OutboundParams, RpcError, code, now_ms};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) fn uncertain(why: &str) -> RpcError {
    RpcError::new(
        code::UNCONFIRMED,
        format!("iMessage delivery is uncertain: {why}. Check the chat before sending again"),
    )
}

fn storage(error: impl std::fmt::Display) -> RpcError {
    uncertain(&format!("could not record or read send progress ({error})"))
}

pub(super) fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn fingerprint(value: impl Serialize) -> Result<String, RpcError> {
    Ok(hash(&serde_json::to_vec(&value).map_err(storage)?))
}

#[derive(Serialize)]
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
}

impl Part {
    pub fn label(&self) -> String {
        match self {
            Self::File { index, .. } => format!("file {}", index + 1),
            Self::Text { index, .. } => format!("text {}", index + 1),
        }
    }

    fn temp_guid(&self, key: &str) -> String {
        match self {
            Self::File { index, .. } => format!("ouro:att:{key}:{index}"),
            Self::Text { index, .. } => format!("ouro:{key}:{index}"),
        }
    }

    fn matching_guid(
        &self,
        api: &BlueBubblesApi,
        p: &OutboundParams,
        since: u64,
        until: u64,
        deadline: Instant,
    ) -> Result<String, RpcError> {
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
            if row["isFromMe"] != true
                || row["dateCreated"]
                    .as_u64()
                    .is_none_or(|at| !(since..=until).contains(&at))
                || !row["associatedMessageGuid"].is_null()
                || !row["dateRetracted"].is_null()
                || !row["dateEdited"].is_null()
                || row["threadOriginatorGuid"] != serde_json::json!(p.in_reply_to)
                || !row["chatGuid"].is_null() && row["chatGuid"] != p.conversation_id
                || !row["chats"].is_null()
                    && !row["chats"]
                        .as_array()
                        .is_some_and(|chats| chats.iter().any(|c| c["guid"] == p.conversation_id))
            {
                continue;
            }
            let attachments = row["attachments"].as_array().ok_or_else(unknown)?;
            let blob = match self {
                Self::Text { bubble, .. }
                    if attachments.is_empty() && row["text"] == bubble.text =>
                {
                    None
                }
                Self::File {
                    name,
                    bytes,
                    digest,
                    ..
                } if attachments.len() == 1
                    && (row["text"].is_null()
                        || matches!(row["text"].as_str(), Some("" | "\u{fffc}")))
                    && attachments[0]["transferName"] == name.as_str()
                    && attachments[0]["totalBytes"] == *bytes =>
                {
                    let guid = attachments[0]["guid"]
                        .as_str()
                        .filter(|g| !g.is_empty())
                        .ok_or_else(unknown)?;
                    Some((guid, *bytes, digest))
                }
                _ => continue,
            };
            let guid = row["guid"]
                .as_str()
                .filter(|g| !g.trim().is_empty() && !g.starts_with("ouro:"))
                .ok_or_else(unknown)?;
            if found.is_some()
                || row["error"] != 0
                || row["isSent"] != true
                || !row["tempGuid"].is_null()
                    && row["tempGuid"] != self.temp_guid(&p.idempotency_key)
            {
                return Err(unknown());
            }
            found = Some((guid, blob));
        }
        let (guid, blob) = found.ok_or_else(unknown)?;
        if let Some((blob, bytes, digest)) = blob {
            let data = api
                .download(blob, bytes, Some(left()?))
                .map_err(|_| unknown())?;
            if hash(&data) != *digest {
                return Err(unknown());
            }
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

impl Book {
    pub fn open(dir: Option<&Path>) -> Result<Self, RpcError> {
        let (db, owner) = if let Some(dir) = dir {
            std::fs::create_dir_all(dir).map_err(storage)?;
            let owner = File::options()
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join("deliveries.lock"))
                .map_err(storage)?;
            owner.try_lock().map_err(storage)?;
            (
                Connection::open(dir.join("deliveries.db")).map_err(storage)?,
                Some(owner),
            )
        } else {
            (Connection::open_in_memory().map_err(storage)?, None)
        };
        db.busy_timeout(Duration::ZERO).map_err(storage)?;
        db.execute_batch(
            "PRAGMA synchronous = FULL;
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
             CREATE INDEX IF NOT EXISTS pending ON parts(content) WHERE since IS NOT NULL AND guid IS NULL;"
        ).map_err(storage)?;
        Ok(Self { db, _owner: owner })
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
                    .map(|s| serde_json::from_str(&s))
                    .transpose()
                    .map_err(storage)?,
            ),
            Some(_) => return Err(uncertain("the message changed under the same key")),
            None if recovering => return Err(uncertain("no local record of the interrupted send")),
            None => (None, None),
        };
        Ok(Delivery {
            db: &self.db,
            api,
            p,
            key,
            request,
            plan,
            receipt,
        })
    }
}

pub(super) struct Delivery<'a> {
    db: &'a Connection,
    api: &'a BlueBubblesApi,
    p: &'a OutboundParams,
    key: String,
    request: String,
    plan: Option<String>,
    pub receipt: Option<DeliveryReceipt>,
}

impl Delivery<'_> {
    pub fn prepare(&self, parts: &[Part]) -> Result<(), RpcError> {
        let plan = fingerprint(parts)?;
        if let Some(saved) = &self.plan {
            return if saved == &plan {
                Ok(())
            } else {
                Err(uncertain("the files or rendered parts changed"))
            };
        }
        let tx = self.db.unchecked_transaction().map_err(storage)?;
        tx.execute(
            "INSERT INTO sends(key,request,plan) VALUES(?1,?2,?3)",
            params![self.key, self.request, plan],
        )
        .map_err(storage)?;
        for (slot, part) in parts.iter().enumerate() {
            // No key or slot here: two indistinguishable interrupted sends compete for one row.
            let content = match part {
                Part::Text { bubble, .. } => &bubble.text,
                Part::File { digest, .. } => digest,
            };
            let identity = fingerprint((&self.p.conversation_id, &self.p.in_reply_to, content))?;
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
        post: impl FnOnce(&str) -> Result<String, RpcError>,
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
            if guid.trim().is_empty() || guid.starts_with("ouro:") {
                return Err(uncertain("the stored message ID is invalid"));
            }
            return Ok(guid);
        }
        let guid = if let Some(since) = since {
            let until = until.ok_or_else(|| uncertain("the send window is missing"))?;
            let guid = part.matching_guid(self.api, self.p, since, until, deadline)?;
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
                Ok(guid) if !guid.trim().is_empty() && !guid.starts_with("ouro:") => guid,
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
        self.db
            .execute(
                "UPDATE sends SET receipt=?2 WHERE key=?1",
                params![self.key, serde_json::to_string(&receipt).map_err(storage)?],
            )
            .map_err(storage)?;
        Ok(receipt)
    }
}
