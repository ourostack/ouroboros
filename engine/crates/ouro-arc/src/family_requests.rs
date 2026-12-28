//! A step left for review is local to this daemon, never a task, approval or synced instruction.

use crate::util::sha256_hex;
use crate::{ArcStore, Result};
use ouro_core::Trust;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct FamilyRequest {
    pub session: String,
    pub trust: Trust,
    pub step: String,
    pub why: String,
    pub evidence: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_session: Option<TargetSession>,
    pub at_ms: u64,
}

/// What the requester reported, separate from the session and time of the request itself.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetSession {
    pub title: Option<String>,
    pub session_id: Option<String>,
    pub machine: Option<String>,
    pub last_activity: Option<String>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FamilyDecision {
    Done,
    Declined { reason: String },
}

#[derive(Deserialize)]
pub struct FamilyReview {
    pub request: FamilyRequest,
    pub decision: Option<FamilyDecision>,
}

impl ArcStore {
    /// Retain the original evidence and any decision even if the caller retries after a restart.
    pub fn leave_family_request(&self, request: &FamilyRequest) -> Result<String> {
        let id = sha256_hex(&serde_json::to_vec(&(
            &request.session,
            request.trust,
            &request.step,
        ))?);
        self.lock_conn().execute(
            "INSERT INTO runtime_blobs (key, body)
             VALUES ('family_request:' || ?1, json_object('request', json(?2)))
             ON CONFLICT(key) DO NOTHING",
            params![id, serde_json::to_string(request)?],
        )?;
        Ok(id)
    }

    /// Only opaque ids go on the board. Read the lower-trust text separately, by id.
    pub fn pending_family_requests(&self) -> Result<Vec<String>> {
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT substr(key, length('family_request:') + 1) FROM runtime_blobs
                 WHERE key GLOB 'family_request:*' AND json_type(body, '$.decision') IS NULL
                 ORDER BY json_extract(body, '$.request.at_ms'), key",
            )?;
            let ids = stmt.query_map([], |r| r.get(0))?;
            Ok(ids.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn family_request(&self, id: &str) -> Result<Option<FamilyReview>> {
        let body: Option<String> = self
            .lock_conn()
            .query_row(
                "SELECT body FROM runtime_blobs WHERE key = 'family_request:' || ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(body.as_deref().map(serde_json::from_str).transpose()?)
    }

    /// Only the first decision stands, even when two Family turns review the same step at once.
    pub fn decide_family_request(
        &self,
        id: &str,
        decision: &FamilyDecision,
        session: &str,
        at_ms: u64,
    ) -> Result<bool> {
        Ok(self.lock_conn().execute(
            "UPDATE runtime_blobs SET body = json_set(body, '$.decision', json(?2),
                 '$.decided_by', ?3, '$.decided_at_ms', ?4), generation = generation + 1
             WHERE key = 'family_request:' || ?1 AND json_type(body, '$.decision') IS NULL",
            params![id, serde_json::to_string(decision)?, session, at_ms],
        )? == 1)
    }
}
