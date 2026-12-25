//! Messages a restart kept waiting. Those that came one after another from the same sender are
//! read together in one turn, oldest first and each with its age, instead of one stale turn each.

use crate::{Daemon, Result, TrustSource, TurnRequest, local_time, resume};
use serde_json::Value;

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub(crate) struct Attribution {
    pub trust_source: Option<TrustSource>,
    pub claimed_name: Option<String>,
    pub caller_why: Option<String>,
}

/// All of `req` but its words: who sent it, how far they are trusted and where the answer goes.
fn asked_by(req: &TurnRequest) -> Option<Value> {
    let mut by = serde_json::to_value(req).ok()?;
    // The effective level and bound identity still have to match. How each message
    // got that level, and what its caller said, do not identify a different sender.
    let fields = by.as_object_mut()?;
    for key in [
        "message",
        "inbound_key",
        "trust_source",
        "claimed_name",
        "caller_why",
    ] {
        fields.remove(key);
    }
    req.media.is_empty().then_some(by)
}

/// The message a turn reads when it takes in `waited`, each with when it was sent.
fn together(waited: &[(String, u64)], now_ms: u64) -> String {
    let mut text = String::from(if waited.len() == 1 {
        "[A restart kept this message waiting until now. It may be settled or out of date, so \
         check before you act on it.]"
    } else {
        "[A restart kept these messages waiting until now, oldest first. Some may be settled or \
         out of date, so check before you act on them. One reply answers them all.]"
    });
    for (message, sent) in waited {
        let ago = local_time::ago(now_ms.saturating_sub(*sent));
        text.push_str(&format!("\n\n[Sent {ago}]\n{message}"));
    }
    text
}

impl Daemon {
    /// Has `req`, a turn that saved nothing before a restart, read the messages from the same
    /// sender right behind it in `later` too. Says which keys it took in.
    pub(crate) fn read_together(
        &self,
        req: &TurnRequest,
        later: &[TurnRequest],
    ) -> Result<Vec<String>> {
        // A turn that can't start yet leaves the others as they are.
        self.check_ready()?;
        self.pin_lane(req.lane)?;
        let history = self.load_history(&self.canonical_request(req).session)?;
        let waits = |req: &TurnRequest| {
            let mut started = history.iter().filter_map(resume::turn_key);
            !started.any(|key| Some(key) == req.inbound_key.as_deref())
        };
        let (Some(key), true) = (&req.inbound_key, waits(req)) else {
            return Ok(Vec::new());
        };
        let by = asked_by(req);
        let same = |next: &&TurnRequest| by.is_some() && asked_by(next) == by && waits(next);
        let behind = later.iter().take_while(same);
        let behind: Vec<&str> = behind.filter_map(|r| r.inbound_key.as_deref()).collect();
        Ok(self
            .arc_store()?
            .wait_together(key, &behind, self.clock.now_ms())?)
    }

    /// Turn `key` as recorded, with the messages a restart kept waiting. Older batches
    /// lack per-message sources; don't attribute the entire batch to its first caller.
    pub(crate) fn with_those_that_waited(&self, key: &str) -> Result<Option<TurnRequest>> {
        let arc = self.arc_store()?;
        let waited = arc.waited_together(key)?;
        if waited.is_empty() {
            return Ok(None);
        }
        let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
        let recorded = arc.find_payload(sql, &[key])?.unwrap_or_default();
        let mut req: TurnRequest =
            serde_json::from_value(recorded).map_err(ouro_arc::ArcError::from)?;
        if waited.len() > 1 {
            req.waited_context
                .resize_with(waited.len(), Attribution::default);
        } else {
            req.waited_context.clear();
        }
        Ok(Some(TurnRequest {
            message: together(&waited, self.clock.now_ms()),
            ..req
        }))
    }
}
