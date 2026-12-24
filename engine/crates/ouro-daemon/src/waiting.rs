//! Messages a restart kept waiting. Those that came one after another from the same sender are
//! read together in one turn, oldest first and each with its age, instead of one stale turn each.
//!
//! The turn runs under the first message's key, and the others are recorded as joined to it
//! (`ArcStore::join_turn`) before it runs. Whatever becomes of that turn is then true of them all,
//! across another restart too.

use crate::{Daemon, DaemonError, Result, TurnReport, TurnRequest, local_time, resume};
use ouro_arc::{ArcStore, TurnStart};
use serde_json::Value;
use std::collections::VecDeque;

/// One turn to run, and the later messages it reads too.
pub(crate) struct Next {
    pub(crate) req: TurnRequest,
    read: Vec<TurnRequest>,
}

fn key(req: &TurnRequest) -> &str {
    req.inbound_key.as_deref().unwrap_or_default()
}

/// All of `req` but its words: who sent it, how far they are trusted and where the answer goes.
fn asked_by(req: &TurnRequest) -> Option<Value> {
    let mut by = serde_json::to_value(req).ok()?;
    by["message"].take();
    by["inbound_key"].take();
    req.media.is_empty().then_some(by)
}

/// `reqs` as the one message their turn reads.
fn together(arc: &ArcStore, reqs: &[&TurnRequest], now_ms: u64) -> Result<String> {
    let mut text = String::from(
        "[A restart kept what follows waiting until now, oldest first. Some of it may be settled \
         or out of date, so check before you act on it. One reply answers it all.]",
    );
    for req in reqs {
        let sent = arc.inbound_received_ms(key(req))?.unwrap_or(now_ms);
        let ago = local_time::ago(now_ms.saturating_sub(sent));
        text.push_str(&format!("\n\n[Sent {ago}]\n{}", req.message));
    }
    Ok(text)
}

impl Daemon {
    /// Takes the next turn off `left`, the messages of one conversation in the order they came.
    pub(crate) fn next_waiting(&self, left: &mut VecDeque<TurnRequest>) -> Option<Result<Next>> {
        let req = left.pop_front()?;
        Some(self.with_those_after(req, left))
    }

    fn with_those_after(
        &self,
        mut req: TurnRequest,
        left: &mut VecDeque<TurnRequest>,
    ) -> Result<Next> {
        let (arc, now) = (self.arc_store()?, self.clock.now_ms());
        let history = self.load_history(&self.canonical_request(&req).session)?;
        let started = |req: &TurnRequest| {
            let mut keys = history.iter().filter_map(resume::turn_key);
            keys.any(|k| k == key(req))
        };
        let (goes_on, by) = (started(&req), asked_by(&req));
        let mut read = Vec::new();
        while let Some(next) = left.front() {
            let with = if goes_on {
                arc.joined_turn(key(next))?.as_deref() == Some(key(&req))
            } else {
                by.is_some() && asked_by(next) == by && !started(next)
            };
            if !with {
                break;
            }
            let Some(next) = left.pop_front() else { break };
            // One its sender has sent again meanwhile runs by itself.
            if let TurnStart::Started { .. } = arc.begin_turn(key(&next), u32::MAX, now)? {
                arc.set_turn_owner(key(&next), &crate::hands::tools::child_registry::owner())?;
                arc.join_turn(key(&req), key(&next), now)?;
                read.push(next);
            }
        }
        if !goes_on || !read.is_empty() {
            let all: Vec<&TurnRequest> = std::iter::once(&req).chain(&read).collect();
            req.message = together(&arc, &all, now)?;
        }
        Ok(Next { req, read })
    }

    /// Ends the messages `next` read as its turn ended. When that turn never ran, they go back on
    /// `left`.
    pub(crate) fn settle_waiting(
        &self,
        next: Next,
        ran: &std::result::Result<TurnReport, DaemonError>,
        left: &mut VecDeque<TurnRequest>,
    ) -> Result<()> {
        let (arc, Next { req, read }) = (self.arc_store()?, next);
        let keys: Vec<&str> = read.iter().map(key).collect();
        let over = match ran {
            Ok(report) => {
                let elsewhere = ["in_progress", "duplicate", "abandoned"];
                let ran = !elsewhere.contains(&report.status.as_str());
                if ran {
                    for key in &keys {
                        arc.complete_turn(key)?;
                    }
                }
                ran
            }
            Err(error) => self.resumed_turn_failed(&req, &keys, error)?,
        };
        if !over {
            for joined in &keys {
                arc.leave_turn(key(&req), joined, self.clock.now_ms())?;
            }
            arc.recover_incomplete_where(u32::MAX, |t| keys.contains(&t.inbound_key.as_str()))?;
            for req in read.into_iter().rev() {
                left.push_front(req);
            }
        }
        Ok(())
    }
}
