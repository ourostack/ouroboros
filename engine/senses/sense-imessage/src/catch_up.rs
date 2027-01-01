//! Picks up the messages BlueBubbles' webhook never delivered.
//!
//! BlueBubbles posts each message once and never again, whatever the answer. Each time the
//! Messages database changes, it posts only what is dated within 30 seconds of its last look, so
//! a message that lands late may never be posted.
//! So the webhook is only the fast way in: every pass also reads BlueBubbles' message list and
//! puts each row through the webhook's own path, which drops what already arrived. Rows are
//! followed by row number, not date, because a late message gets the next row number whatever
//! its date says. Passes have a thread of their own, so a slow one never holds up a webhook; a
//! message both bring at once is one message to the host, which knows it by its key.

use crate::api::ROWS_PER_READ;
use crate::webhook::Webhook;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent};
use ouro_sense_sdk::{OffsetFile, RpcError, now_ms};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

/// How many rows behind the first unhandled one each pass looks again: Messages links a row to
/// its chat after writing it, and BlueBubbles lists it only then.
const LOOK_BACK: u64 = 50;

// 30 s: tooling drain 2026-12-27, BlueBubbles' posting window above; derived.
const POST_WINDOW_MS: u64 = 30_000;
// 1 s: tooling drain 2026-12-27, let Messages finish linking parts before the second look; guess.
const CONFIRM_AFTER: Duration = Duration::from_secs(1);
// 2 s: tooling drain 2026-12-27, leave room for a second sighting after a 54 s delay; guess.
const RETRY_POLL: Duration = Duration::from_secs(2);
// 60 s: tooling drain 2026-12-27, limit extra polling to #3791's delivery window; derived.
const QUICK_POLL_MS: u64 = 60_000;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Place {
    /// The first row the host may not have.
    next_row: u64,
    /// When this sense first ran. Anything dated earlier is history, such as an iCloud sync
    /// brings to a new Mac, and starts no turn.
    since_ms: u64,
}

#[derive(Clone, Copy)]
struct Sighting {
    first_ms: u64,
    /// The last look that would have shown the row and didn't. None after a restart, or when
    /// more rows were waiting than one look reads.
    absent_ms: Option<u64>,
}

pub struct CatchUp {
    webhook: Arc<Webhook>,
    created_ms: u64,
    file: OffsetFile<Place>,
    place: Option<Place>,
    /// When each row was first seen, so faster discovery doesn't shorten its settling time.
    noted: HashMap<u64, Sighting>,
    /// When the last complete look was, and the last row it would have shown.
    looked: Option<(u64, u64)>,
    handled: HashSet<u64>,
    problem: Option<String>,
    retry_since: Option<u64>,
}

impl CatchUp {
    pub fn new(webhook: Arc<Webhook>) -> Self {
        Self {
            file: OffsetFile::new(webhook.cfg.staging_dir.join("catch-up.json")),
            webhook,
            created_ms: now_ms(),
            place: None,
            noted: HashMap::new(),
            looked: None,
            handled: HashSet::new(),
            problem: None,
            retry_since: None,
        }
    }

    pub fn pass(&mut self) {
        self.poll(now_ms(), Duration::ZERO, false);
    }

    /// Return how long to wait before checking for a row again. No extra requests
    /// on a quiet connection or when BlueBubbles itself isn't answering.
    pub fn poll(&mut self, now: u64, interval: Duration, push_retrying: bool) -> Duration {
        if push_retrying {
            self.retry_since.get_or_insert(now);
        } else if self
            .retry_since
            .is_some_and(|at| now.saturating_sub(at) >= QUICK_POLL_MS)
        {
            // Messages can publish its first row after the connection has recovered.
            // Finish the bounded burst of polls even when retries have stopped.
            self.retry_since = None;
        }
        let outcome = self.try_pass(now);
        if let Err(error) = &outcome
            && self.problem.is_none()
        {
            self.log("catch_up_failed", Level::Warn, "error", json!(error));
        }
        self.problem = outcome.as_ref().err().cloned();
        match outcome {
            Ok(true) => interval.min(CONFIRM_AFTER),
            Ok(false)
                if self
                    .retry_since
                    .is_some_and(|at| now.saturating_sub(at) < QUICK_POLL_MS) =>
            {
                interval.min(RETRY_POLL)
            }
            _ => interval,
        }
    }

    pub fn problem(&self) -> Option<String> {
        self.problem.clone()
    }

    fn try_pass(&mut self, now: u64) -> Result<bool, String> {
        let place = match self.place.clone() {
            Some(place) => place,
            None => self.start()?,
        };
        let from = place.next_row.saturating_sub(LOOK_BACK);
        let mut rows = if place.next_row == 0 {
            Vec::new()
        } else {
            self.webhook
                .api
                .message_window(from, place.next_row - 1)
                .map_err(Self::api_problem)?
        };
        let ahead = self
            .webhook
            .api
            .messages_from(place.next_row)
            .map_err(Self::api_problem)?;
        let looked_through = ahead.first().map_or(u64::MAX, |(id, _)| {
            id.saturating_add(ROWS_PER_READ as u64 - 1)
        });
        rows.extend(ahead);
        self.handled.retain(|id| *id >= from);
        let mut refused = false;
        let mut confirm_soon = false;
        for (id, message) in &rows {
            if self.handled.contains(id) {
                continue;
            }
            let seen = self.noted.get(id).copied();
            if seen.is_none_or(|seen| {
                Duration::from_millis(now.saturating_sub(seen.first_ms)) < CONFIRM_AFTER
            }) {
                confirm_soon |= message["isFromMe"] == false
                    && message["dateCreated"].as_u64().is_some_and(|sent| {
                        sent >= place.since_ms && now.saturating_sub(sent) > POST_WINDOW_MS
                    });
                continue;
            }
            if message["dateCreated"].as_u64() >= Some(place.since_ms) {
                let guid = message["guid"].clone();
                let reply = self
                    .webhook
                    .accept(json!({"type": "new-message", "data": message}));
                match reply.status {
                    200 if reply.body == "ok" => {
                        // From `absent_ms` to this line is the longest the message can have
                        // waited here. The rest of its delay came before BlueBubbles had it.
                        self.webhook.telemetry.emit(
                            TelemetryEvent::new(
                                "sense_imessage",
                                "inbound_caught_up",
                                Level::Warn,
                                now_ms(),
                            )
                            .attr("guid", guid)
                            .attr("sent_ms", message["dateCreated"].clone())
                            .attr("absent_ms", json!(seen.and_then(|seen| seen.absent_ms))),
                        );
                    }
                    200 | 400 => {}
                    // The host can't take it now: this row and those after it wait their turn.
                    _ => {
                        refused = true;
                        break;
                    }
                }
            }
            self.handled.insert(*id);
        }
        self.noted = rows
            .iter()
            .map(|(id, _)| {
                let first = || Sighting {
                    first_ms: now,
                    absent_ms: self
                        .looked
                        .and_then(|(at, through)| (*id <= through).then_some(at)),
                };
                (*id, self.noted.get(id).copied().unwrap_or_else(first))
            })
            .collect();
        self.looked = Some((now, looked_through));
        // The rows looked at again are behind the place, and never move it back.
        let waiting = rows
            .iter()
            .find(|(id, _)| *id >= place.next_row && !self.handled.contains(id));
        // A newly linked lookback row needs a second sighting before it can survive a jump.
        let waiting_behind = rows
            .iter()
            .any(|(id, _)| *id < place.next_row && !self.handled.contains(id));
        let next_row = match (refused || waiting_behind, waiting, rows.last()) {
            (true, _, _) => place.next_row,
            (false, Some((id, _)), _) => *id,
            (false, None, Some((id, _))) => place.next_row.max(id + 1),
            (false, None, None) => place.next_row,
        };
        let place = Place { next_row, ..place };
        if self.place.as_ref() != Some(&place) {
            self.file
                .save(&place)
                .map_err(|e| format!("iMessage catch-up could not save its place: {e}"))?;
            self.place = Some(place);
        }
        Ok(confirm_soon && !refused)
    }

    /// Where the last run stopped. The first run starts after the newest message, and so does a
    /// run that finds the Messages database started over.
    fn start(&self) -> Result<Place, String> {
        let newest = self.webhook.api.newest_row().map_err(Self::api_problem)?;
        let after_newest = newest.map_or(0, |id| id + 1);
        let saved = self.file.load().unwrap_or_else(|e| {
            self.log(
                "catch_up_failed",
                Level::Error,
                "error",
                json!(e.to_string()),
            );
            None
        });
        let mut place = saved.unwrap_or(Place {
            next_row: after_newest,
            since_ms: self.created_ms,
        });
        if newest.is_none_or(|id| id < place.next_row.saturating_sub(LOOK_BACK)) {
            place.next_row = after_newest;
        }
        Ok(place)
    }

    fn api_problem(error: RpcError) -> String {
        let problem = if error.data.as_ref().is_some_and(|d| d["not_sent"] == true) {
            "BlueBubbles cannot be reached"
        } else {
            "BlueBubbles could not return its messages"
        };
        format!(
            "{problem}: {}; check BlueBubbles, then run `ouro doctor` again",
            error.message
        )
    }

    fn log(&self, name: &str, level: Level, key: &str, value: Value) {
        self.webhook
            .telemetry
            .emit(TelemetryEvent::new("sense_imessage", name, level, now_ms()).attr(key, value));
    }
}
