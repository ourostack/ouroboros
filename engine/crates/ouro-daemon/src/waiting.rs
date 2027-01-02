//! Messages a restart kept waiting. Those that came one after another from the same sender are
//! read together in one turn, oldest first and each with its age, instead of one stale turn each.
//!
//! And messages whose turn failed while their sender still listened. The sender's next message
//! brings along those an outage failed, and the agent judges what of them still matters. For the
//! rest the agent is woken, once a model answers.

use crate::heart::scheduler::is_occurrence;
use crate::imessage_health::{STOOD_STILL, STOPPED_ON_REQUEST};
use crate::in_front::Said;
use crate::{
    Daemon, DaemonError, Result, TrustSource, TurnRequest, local_time,
    neutralize_turn_context_tags, resume,
};
use ouro_arc::{ArcStore, ReplayTurn, TurnStatus, UNANSWERED_WAKE};
use ouro_core::exec::Trust;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::turn::{TurnError, TurnOutcome};
use ouro_core::{ModelError, OsRng, random_hex};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::{MutexGuard, PoisonError};

/// The conversation `ouro-v2 doctor` tells the agent its news in.
pub(crate) const DOCTOR: &str = "mcp:local:doctor";

/// How long the sender of a failed message has to send it again before the agent is woken for it.
/// Slugger's session on ouroboros#4893, 2026-12-29: as long as a failed scheduled run waits
/// before its last try. A guess: nobody has measured how soon senders try again.
const TRY_AGAIN_MS: u64 = 300_000;

/// How much of a sender's failed messages is shown with its next one, in bytes. The rest is left
/// to the wake, which only names them.
/// 8 KB: Slugger's session on ouroboros#4893 2026-12-29, several alerts fit and it is a small part of any model's window; guess, not measured
const MAX_SHOWN_BYTES: usize = 8_000;

/// How many failed messages one wake lists. The rest come in the next, five minutes later.
/// 50: Slugger's session on ouroboros#4893 2026-12-29, more than one incident has left so far and a short read; guess, not measured
const MAX_LISTED: usize = 50;

/// How long until failed messages are looked at again whose sender is in a turn, which may show them.
/// Slugger's session on ouroboros#4893, 2026-12-29: a guess; a look costs a query and no model.
const LOOK_AGAIN_MS: u64 = 60_000;

/// What the wake for failed messages has done so far.
#[derive(Default)]
pub(crate) struct UnansweredWake {
    /// The keys its latest run lists.
    telling: Vec<String>,
    /// The keys in lists the model refused. Listed again, they could have the others refused too.
    refused: HashSet<String>,
    /// The turns that go on after their approval right now.
    going_on: HashSet<String>,
}

/// Keeps what a turn was shown from being told again while it goes on after its approval.
pub(crate) struct GoingOn<'a> {
    daemon: &'a Daemon,
    key: String,
}

impl Drop for GoingOn<'_> {
    fn drop(&mut self) {
        self.daemon.lock_wake().going_on.remove(&self.key);
    }
}

/// The turn that was shown failed message `turn` and then waited for an approval.
fn shown_to(turn: &ReplayTurn) -> Option<&str> {
    turn.payload["shown_to"]["turn"].as_str()
}

/// Whether whoever could be told that a turn failed with `why` knows: they ran the command, or
/// stopped the turn, or it stood still and the agent was told then.
fn known(turn: &Value, why: &str) -> bool {
    turn["command"] == true || why == STOPPED_ON_REQUEST || why.starts_with(STOOD_STILL)
}

/// [`known`], or its sender sends it again by itself, as `doctor` does while it still holds.
pub(crate) fn sender_sees_to_it(turn: &Value, why: &str) -> bool {
    known(turn, why) || turn["session"] == DOCTOR
}

/// Whether a turn failed with `why` because no model could be reached. Another failure may come
/// from the message itself, and would then fail each turn that shows it.
fn in_an_outage(why: &str) -> bool {
    let why = why.strip_prefix("turn failed: ").unwrap_or(why);
    ["provider unavailable", "rate limited", "credits or quota"]
        .iter()
        .any(|outage| why.starts_with(outage))
}

/// How a failed message's line starts in the list the agent is woken with.
pub(crate) fn listed(key: &str) -> String {
    format!("- `{key}`: ")
}

fn request(turn: &ReplayTurn) -> Option<TurnRequest> {
    serde_json::from_value(turn.payload.clone()).ok()
}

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

/// Whether the scheduler runs failed turn `key` again itself.
fn runs_again(key: &str) -> bool {
    is_occurrence(key) || crate::heart::asks::goes_on(Some(key))
}

impl Daemon {
    /// The unfinished turns that `keep` accepts, oldest first. Changes none of them.
    fn unfinished(arc: &ArcStore, keep: impl Fn(&ReplayTurn) -> bool) -> Result<Vec<ReplayTurn>> {
        let found = RefCell::new(Vec::new());
        arc.recover_incomplete_where(u32::MAX, |turn| {
            if keep(turn) {
                found.borrow_mut().push(turn.clone());
            }
            false
        })?;
        Ok(found.into_inner())
    }

    fn lock_wake(&self) -> MutexGuard<'_, UnansweredWake> {
        self.unanswered_wake
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Turn `key` goes on after its approval until the guard is dropped.
    pub(crate) fn goes_on_with(&self, key: &str) -> GoingOn<'_> {
        self.lock_wake().going_on.insert(key.to_string());
        GoingOn {
            daemon: self,
            key: key.to_string(),
        }
    }

    /// Turn `key` went on after its approval and ended with `result`. An answer settles the failed
    /// messages it was shown, and another approval holds them. After any other end they are owed.
    pub(crate) fn went_on_with(
        &self,
        arc: &ArcStore,
        key: &str,
        result: &std::result::Result<TurnOutcome, TurnError>,
    ) {
        let noted = match result {
            Ok(TurnOutcome::Completed { .. }) => {
                Self::saw_failed(arc, |t| shown_to(t) == Some(key))
            }
            Ok(TurnOutcome::AwaitingApproval(cp)) => {
                arc.hold_failed_turns(key, &cp.id).map_err(Into::into)
            }
            _ => Ok(()),
        };
        // The approved call has run, so this can't fail the turn. At worst they are told twice.
        if let Err(error) = noted {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "failed_messages_unsettled",
                    Level::Warn,
                    self.clock().now_ms(),
                )
                .attr("error", error.to_string()),
            );
        }
    }

    /// Whether the turn that was shown failed message `turn` can still answer it: its approval can
    /// still come, or it is among those `going_on`.
    fn still_shown(
        &self,
        arc: &ArcStore,
        going_on: &HashSet<String>,
        turn: &ReplayTurn,
    ) -> Result<bool> {
        let (Some(reader), Some(approval)) = (
            shown_to(turn),
            turn.payload["shown_to"]["approval"].as_str(),
        ) else {
            return Ok(false);
        };
        let now_ms = self.clock().now_ms();
        Ok(going_on.contains(reader)
            || arc
                .get_approval_with_generation(approval)?
                .is_some_and(|a| {
                    a.checkpoint.stage.is_pending() && now_ms < a.checkpoint.expires_at_ms
                }))
    }

    /// The failed messages that turn `key` of `req` lists, when it is the wake that tells of them.
    pub(crate) fn listed_in(arc: &ArcStore, req: &TurnRequest, key: &str) -> Result<Vec<String>> {
        if !req
            .session
            .strip_prefix("scheduled:")
            .is_some_and(|id| id.starts_with(UNANSWERED_WAKE))
        {
            return Ok(Vec::new());
        }
        let started_with = Self::recorded_message(arc, key)?;
        let mut keys: Vec<String> = Self::unanswered(arc)?
            .into_iter()
            .map(|t| t.inbound_key)
            .collect();
        keys.retain(|key| started_with.contains(&listed(key)));
        Ok(keys)
    }

    /// What turn `key` was first asked: one that a restart cut off goes on with the list it
    /// started with, whatever has failed since.
    fn recorded_message(arc: &ArcStore, key: &str) -> Result<String> {
        let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
        let turn = arc.find_payload(sql, &[key])?.unwrap_or_default();
        Ok(turn["message"].as_str().unwrap_or_default().to_string())
    }

    /// The messages whose turn failed and that nobody has seen to since.
    fn unanswered(arc: &ArcStore) -> Result<Vec<ReplayTurn>> {
        let elsewhere = arc.elsewhere();
        Self::unfinished(arc, |turn| {
            turn.payload["sense_id"].is_null()
                && !runs_again(&turn.inbound_key)
                && !elsewhere(turn.machine_id.as_deref())
                && turn
                    .last_error
                    .as_ref()
                    .is_some_and(|why| !sender_sees_to_it(&turn.payload, why))
        })
    }

    /// What turn `key` of `req` is shown of its sender's earlier messages that an outage failed, and
    /// their keys. The agent never saw those, and only it can tell whether this one replaces them.
    pub(crate) fn failed_before(
        &self,
        arc: &ArcStore,
        req: &TurnRequest,
        key: &str,
    ) -> Result<Option<(String, Vec<String>)>> {
        let Some(by) = asked_by(req) else {
            return Ok(None);
        };
        // A running wake is telling the agent of these already.
        let telling = self.telling(arc)?;
        let going_on = self.lock_wake().going_on.clone();
        let failed = Self::unfinished(arc, |turn| {
            !telling.contains(&turn.inbound_key)
                && turn.payload["session"] == req.session.as_str()
                && turn.payload["sense_id"].is_null()
                && turn.inbound_key != key
                && !runs_again(&turn.inbound_key)
                && turn.last_error.as_ref().is_some_and(|why| {
                    let same = turn.payload["message"] == req.message.as_str();
                    (same || in_an_outage(why)) && !known(&turn.payload, why)
                })
                && request(turn)
                    .and_then(|earlier| asked_by(&earlier))
                    .as_ref()
                    == Some(&by)
        })?;
        let mut owed = Vec::new();
        for turn in failed {
            if !self.still_shown(arc, &going_on, &turn)? {
                owed.push(turn);
            }
        }
        let failed = owed;
        // One that was sent several times is shown once, as it last failed. The newest go first when
        // not all fit.
        let mut shown: Vec<(&str, &ReplayTurn)> = Vec::new();
        let mut keys = Vec::new();
        let mut bytes = 0;
        for turn in failed.iter().rev() {
            let said = turn.payload["message"].as_str().unwrap_or_default();
            if !shown.iter().any(|(other, _)| *other == said) {
                // The new message itself isn't repeated.
                let adds = if said == req.message { 0 } else { said.len() };
                if bytes + adds > MAX_SHOWN_BYTES {
                    continue;
                }
                bytes += adds;
                shown.push((said, turn));
            }
            keys.push(turn.inbound_key.clone());
        }
        if shown.is_empty() {
            return Ok(None);
        }
        shown.reverse();
        let mut text = String::from(
            "[harness: earlier messages from this sender that you haven't answered, oldest first. \
             Their turns failed, and they won't come again. A turn may have acted before it \
             failed, so check before you repeat anything. The sender's new message may replace \
             them. Deal with any that still asks for something else.]",
        );
        let now_ms = self.clock().now_ms();
        for (said, turn) in shown {
            let ago = turn.last_started_ms.map_or(String::new(), |at| {
                format!(", {}", local_time::ago(now_ms.saturating_sub(at)))
            });
            let why = turn.last_error.as_deref().unwrap_or_default();
            let said = if said == req.message {
                "It said the same as the new message."
            } else {
                said
            };
            let line = self
                .redactor()
                .redact(&format!("\n[Failed{ago}: {why}]\n{said}"));
            text.push_str(&neutralize_turn_context_tags(&line));
        }
        Ok(Some((text, keys)))
    }

    /// Shows the turn of `cancel`, which goes on in `session` with a call it asked about, what of
    /// `since` it may not have read. What it shows is added to `shown`, and isn't shown again. A
    /// sense shows its own messages when the turn goes on in its chat (`in_chat`).
    pub(crate) fn show_unanswered(
        &self,
        since: &[Said],
        session: &str,
        in_chat: bool,
        cancel: &ouro_core::CancelToken,
        shown: &mut HashSet<String>,
    ) {
        for said in since.iter().filter(|said| said.is_new_to(session)) {
            let text = said.words();
            if in_chat && said.is_from_a_sense() || text.trim().is_empty() {
                continue;
            }
            if shown.insert(said.key.clone()) {
                let answered = match said.unanswered {
                    true => ", and has no answer",
                    false => " in another thread",
                };
                cancel.steer_overheard(self.redactor().redact(&format!(
                    "[This was written here after you asked{answered}.]\n{text}"
                )));
            }
        }
    }

    /// The failed messages that a wake running on this machine lists.
    fn telling(&self, arc: &ArcStore) -> Result<Vec<String>> {
        let wake = self
            .unanswered_wake
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let running = !wake.telling.is_empty() && Self::unanswered_wake_is(arc, &["running"])?;
        Ok(if running {
            wake.telling.clone()
        } else {
            Vec::new()
        })
    }

    /// Settles the failed messages `seen` accepts, because the agent has now seen them. One that
    /// was sent again under its own key meanwhile is running, and is left alone.
    fn saw_failed(arc: &ArcStore, seen: impl Fn(&ReplayTurn) -> bool) -> Result<()> {
        arc.recover_incomplete_where(0, |t| t.last_error.is_some() && seen(t))?;
        Ok(())
    }

    /// Has the agent woken for `req`, whose turn failed with its sender listening, unless the
    /// sender gets through first.
    pub(crate) fn heard_turn_failed(&self, req: &TurnRequest, error: &DaemonError) -> Result<()> {
        if let DaemonError::Turn(TurnError::Model(ModelError::Cancelled)) = error {
            return Ok(());
        }
        let Some(key) = &req.inbound_key else {
            return Ok(());
        };
        let arc = self.arc_store()?;
        // Its last try: it can't be sent again under this key, so there is nothing to wait for.
        if arc
            .turn_attempt(key)?
            .is_some_and(|t| t.status == TurnStatus::Abandoned)
        {
            let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
            let turn = arc.find_payload(sql, &[key])?.unwrap_or_default();
            if sender_sees_to_it(&turn, &error.to_string()) {
                return Ok(());
            }
            return self.unheard_turn_failed(req, error);
        }
        let _one_wake = self.unanswered_wake.lock();
        let failed = Self::unanswered(&arc)?;
        if !failed.iter().any(|t| t.inbound_key == *key) || Self::unanswered_wake_waits(&arc)? {
            return Ok(());
        }
        let now_ms = self.clock().now_ms();
        let mut task = arc.wake_task(
            format!("{UNANSWERED_WAKE}{now_ms}-{}", random_hex(&OsRng, 4)),
            "Messages that failed".into(),
            "When this runs, it lists the messages that failed and that nobody has seen to since. \
             With none left it wakes nobody."
                .into(),
            Trust::Family.as_str(),
            now_ms.saturating_add(TRY_AGAIN_MS),
        );
        task.created_at_ms = Some(now_ms);
        arc.create_local_task(&task, None)?;
        self.mark_snapshots_dirty();
        Ok(())
    }

    /// Whether this machine has a task that will wake the agent for what is unanswered.
    pub(crate) fn unanswered_wake_waits(arc: &ArcStore) -> Result<bool> {
        Self::unanswered_wake_is(arc, &["active", "running"])
    }

    fn unanswered_wake_is(arc: &ArcStore, statuses: &[&str]) -> Result<bool> {
        let elsewhere = arc.elsewhere();
        Ok(arc.list_scheduled_tasks()?.iter().any(|t| {
            t.id.starts_with(UNANSWERED_WAKE)
                && statuses.contains(&t.status.as_str())
                && !elsewhere(t.machine_id.as_deref())
        }))
    }

    /// What the claimed task `id` wakes the agent with. With nothing to tell it settles the task
    /// without a model and gives `None`.
    pub(crate) fn unanswered_prompt(
        &self,
        arc: &ArcStore,
        id: &str,
        claim: &str,
    ) -> Result<Option<String>> {
        let mut wake = self
            .unanswered_wake
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        wake.telling.clear();
        let mut failed = Self::unanswered(arc)?;
        failed.retain(|t| !wake.refused.contains(&t.inbound_key));
        // A running turn of the same sender shows them, and settles them when it ends well.
        let boot = crate::hands::tools::child_registry::owner()["boot"].clone();
        let running = Self::unfinished(arc, |turn| {
            turn.last_error.is_none() && turn.payload["owner"]["boot"] == boot
        })?;
        let shown_by: Vec<Value> = running
            .iter()
            .filter_map(|turn| asked_by(&request(turn)?))
            .collect();
        let mut owed = Vec::new();
        for turn in &failed {
            if !self.still_shown(arc, &wake.going_on, turn)? {
                owed.push(turn);
            }
        }
        let untold: Vec<(String, String)> = owed
            .into_iter()
            .filter(|turn| {
                let by = request(turn).and_then(|req| asked_by(&req));
                !by.is_some_and(|by| shown_by.contains(&by))
            })
            .take(MAX_LISTED)
            .map(|t| {
                (
                    t.inbound_key.clone(),
                    t.last_error.clone().unwrap_or_default(),
                )
            })
            .collect();
        if !untold.is_empty() {
            wake.telling
                .extend(untold.iter().map(|(key, _)| key.clone()));
            return Ok(Some(self.unanswered_list(arc, &untold)?));
        }
        let again = (!failed.is_empty()).then_some(LOOK_AGAIN_MS);
        self.look_again(arc, id, claim, again)?;
        Ok(None)
    }

    /// Settles what the turn `run` of the claimed task `id` told the agent of, then the task: it is
    /// over once nothing is left to tell. A run that failed or was `stopped` told nothing. One that
    /// was refused isn't asked again about the same messages.
    pub(crate) fn unanswered_told(
        &self,
        arc: &ArcStore,
        run: &str,
        id: &str,
        claim: &str,
        stopped: bool,
    ) -> Result<()> {
        let refused = arc.turn_refused(run)?;
        let over = refused
            || !stopped
                && arc
                    .turn_attempt(run)?
                    .is_some_and(|t| t.status == TurnStatus::Completed);
        let prompt = Self::recorded_message(arc, run)?;
        let told = |key: &str| over && prompt.contains(&listed(key));
        // The run waits for an approval, or did: what came of that settles them, or nothing does.
        let waited = |turn: &ReplayTurn| shown_to(turn) == Some(run);
        if !refused {
            Self::saw_failed(arc, |t| told(&t.inbound_key) && !waited(t))?;
        }
        let mut wake = self
            .unanswered_wake
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let left = Self::unanswered(arc)?;
        if refused {
            let keys = left.iter().map(|t| &t.inbound_key);
            wake.refused.extend(keys.filter(|key| told(key)).cloned());
        }
        let again = left
            .iter()
            .any(|t| (!told(&t.inbound_key) || waited(t)) && !wake.refused.contains(&t.inbound_key))
            .then_some(TRY_AGAIN_MS);
        self.look_again(arc, id, claim, again)
    }

    fn look_again(
        &self,
        arc: &ArcStore,
        id: &str,
        claim: &str,
        after_ms: Option<u64>,
    ) -> Result<()> {
        if let Some(after_ms) = after_ms {
            let at_ms = self.clock().now_ms().saturating_add(after_ms);
            arc.retry_scheduled_task(id, claim, at_ms)?;
        } else {
            arc.complete_scheduled_task(id, claim, "completed")?;
        }
        self.mark_snapshots_dirty();
        Ok(())
    }
}
