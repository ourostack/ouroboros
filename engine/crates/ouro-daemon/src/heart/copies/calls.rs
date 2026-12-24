//! Messages one machine sends through a sense that only another of the agent's machines has.
//!
//! The sending copy names the machine that has the sense and leaves the call for it on the
//! bundle's git remote, sealed like the notes. That machine makes the call as its own daemon
//! would, under the call's id, so making it twice sends once, and leaves the answer the same
//! way. Nothing is reserved. Both sides go by the time the call was left: after [`SILENT`] the
//! other machine refuses it, and soon after that the sender stops waiting and says what it
//! doesn't know. The machines' clocks must agree to well within that.

use super::*;
use crate::hands::tools::sent_key;
use ouro_arc::SENT_ELSEWHERE;
use ouro_core::{CancelToken, Trust};
use std::collections::HashMap;

/// Calls for a machine are at `<CALLS><machine>/<id>`, answers for it at `<ANSWERS><machine>/<id>`.
const CALLS: &str = "refs/ouro/calls/";
const ANSWERS: &str = "refs/ouro/answers/";
/// The calls this copy hasn't had an answer to.
const KIND_CALLS: &str = "calls_to_copies";
/// How often a copy looks for calls: a person is waiting, and a look is one small fetch. Chosen by
/// the agent that wrote this, 2026-12-23, by judgement.
const LOOK_FOR_CALLS: Duration = Duration::from_secs(10);
/// How often a sender looks for its answer. Chosen the same way.
const LOOK_FOR_ANSWER: Duration = Duration::from_secs(2);
/// How long a sender waits: until the other machine refuses the call, and [`BEAT`] for its answer.
const WAIT: u64 = SILENT + BEAT;
/// The same words from the same session mean the same call while it has no receipt. After a day
/// they are new, as an owed message is stale. Chosen by the agent that wrote this, 2026-12-23, by
/// judgement: long enough for an agent to come back to it, short of tomorrow's "good morning".
const SAME_CALL: u64 = 20 * 60 * MINUTE;

/// A `send_message` for another machine to make.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub id: String,
    /// The machine that makes it, and what people call it.
    to: String,
    to_name: String,
    from: String,
    /// The session that sends, as [`abroad`] names it.
    pub session: String,
    pub trust: Trust,
    pub input: Value,
    /// What its first try was sent under here.
    key: String,
    at_ms: u64,
    /// When it was last left for the other machine.
    left_ms: u64,
}

/// `session` as another machine knows it, never taken for one of its own.
fn abroad(session: &str) -> String {
    format!("{session} on another machine")
}

/// Why there is no receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoReceipt {
    pub why: String,
    /// The message certainly didn't go out.
    pub never_sent: bool,
}

impl NoReceipt {
    fn unsent(why: impl std::fmt::Display) -> Self {
        Self {
            why: format!("{why}. Nothing was sent."),
            never_sent: true,
        }
    }

    fn unknown(why: impl std::fmt::Display) -> Self {
        Self {
            why: format!(
                "{why}, so it may have gone out. Sending the same text again from this session \
                 asks about this one and doesn't send a second; other words send a new message."
            ),
            never_sent: false,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Answer {
    id: String,
    /// Which time it was asked: one that failed then says nothing of a later try.
    left_ms: u64,
    said: Result<String, NoReceipt>,
}

/// What this copy knows of calls.
#[derive(Default)]
pub(super) struct Calls {
    makes: std::sync::OnceLock<std::sync::Weak<Daemon>>,
    /// Its own, since the notes clear theirs to say goodbye.
    stop: AtomicBool,
    /// Held while git runs in the calls' repository.
    git: Mutex<()>,
    /// The answers given since this daemon started and whether they were left, by the call's id
    /// and when it was left: one left again after its answer was dropped is answered again.
    answers: Mutex<HashMap<(String, u64), (Answer, bool)>>,
}

impl Calls {
    /// Whether this copy makes other copies' calls.
    pub(super) fn made_here(&self) -> bool {
        self.makes.get().is_some()
    }
}

impl Copies {
    /// Ends the waits for other machines' answers, and making their calls.
    pub(crate) fn stop_calls(&self) {
        self.calls.stop.store(true, Ordering::SeqCst);
    }

    /// Has `daemon` make the calls other copies leave for this machine.
    pub fn make_calls_with(&self, daemon: &Arc<Daemon>) {
        let _ = self.calls.makes.set(Arc::downgrade(daemon));
    }

    /// The machines, by name, where each sense of the agent is connected now, other than here.
    pub fn senses_elsewhere(&self) -> BTreeMap<String, Vec<String>> {
        let now = self.clock.now_ms();
        let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for peer in lock(&self.state).peers.values().filter(|p| p.alive(now)) {
            for sense in &peer.note.senses {
                let on = found.entry(sense.clone()).or_default();
                on.push(peer.note.name.clone());
            }
        }
        found
    }

    /// Whether `input`, a `send_message` call, goes through [`Self::send_through_another`]: its
    /// sense isn't `connected` here, or another machine may have sent it already. One this machine
    /// tried itself stays here.
    pub fn carries(&self, connected: bool, session: &str, key: &str, input: &Value) -> bool {
        let others = {
            let state = lock(&self.state);
            !state.peers.is_empty() || !state.unread.is_empty()
        };
        let tried = self.store.get_side_effect(key).ok().flatten();
        self.unanswered(session, key, input).is_some()
            || tried.as_ref().is_some_and(|t| t.action == SENT_ELSEWHERE)
            || others && !connected && tried.is_none_or(|t| t.receipt.is_some())
    }

    /// Sends `input`, a `send_message` call, through the machine that has its sense, and returns
    /// what it said. `key` is the same for the same call made again.
    pub fn send_through_another(
        &self,
        session: &str,
        trust: Trust,
        key: &str,
        input: &Value,
        cancel: &CancelToken,
    ) -> Result<String, NoReceipt> {
        let _within = cancel.within(Duration::from_millis(WAIT) + GIT_LIMIT);
        let sent = self.store.get_side_effect(key).ok().flatten();
        if let Some(receipt) = sent.and_then(|s| s.receipt) {
            return Ok(receipt.to_string());
        }
        let sense = input["sense"].as_str().unwrap_or_default().trim();
        let waiting = self.unanswered(session, key, input);
        let mut asked = waiting.is_some();
        if self.paused(sense) {
            let why = "outbound messaging is paused";
            return Err(if asked {
                NoReceipt::unknown(format!("{why}, and an earlier try has no receipt"))
            } else {
                NoReceipt::unsent(why)
            });
        }
        let now = self.clock.now_ms();
        let mut call = match waiting {
            Some(call) => call,
            None => {
                let (call, left_before) =
                    self.new_call(sense, session, trust, key, input, now, cancel)?;
                asked = left_before;
                let body = serde_json::to_value(&call).map_err(NoReceipt::unsent)?;
                self.store
                    .put_record(KIND_CALLS, &call.id, &body)
                    .map_err(NoReceipt::unsent)?;
                call
            }
        };
        call.trust = call.trust.min(trust);
        call.left_ms = now;
        let at = format!("{CALLS}{}/{}", call.to, call.id);
        let mut left = Err(String::new());
        let began = std::time::Instant::now();
        loop {
            if left.is_err() {
                left = self.leave(&at, &call);
            }
            match self.answer_to(&call) {
                Some(Ok(receipt)) => return Ok(self.keep_receipt(&call, key, &receipt)),
                // Only once that machine can't find it again.
                Some(Err(e)) if e.never_sent && self.withdraw(&call) => return Err(e),
                Some(Err(e)) if e.never_sent => return Err(NoReceipt::unknown(e.why)),
                Some(Err(e)) => return Err(e),
                None => {}
            }
            let late = self.waited(call.left_ms, began);
            let paused = self.paused(sense);
            if late || paused || self.ends(cancel) {
                // Only this machine takes a call off, so one that isn't there never was.
                let seen = self.calls_git(&["ls-remote", &self.place.remote, &at]);
                let never = seen.is_ok_and(|refs| refs.is_empty());
                self.take_back(&at);
                return Err(match left {
                    // One still on its way would be refused by now.
                    Err(why) if late && never && !asked && self.withdraw(&call) => {
                        NoReceipt::unsent(format!(
                            "{} has `{sense}`, but the message couldn't be handed to it ({why})",
                            call.to_name
                        ))
                    }
                    _ if paused => NoReceipt::unknown(format!(
                        "outbound messaging is paused, and {} hasn't said whether it sent this",
                        call.to_name
                    )),
                    _ => NoReceipt::unknown(format!(
                        "{} has `{sense}` and hasn't said whether it sent this",
                        call.to_name
                    )),
                });
            }
            std::thread::sleep(LOOK_FOR_ANSWER);
        }
    }

    /// Keeps the receipt of `call` as this machine's own send under `key`, and under the first
    /// try's, so a turn that a restart starts over finds it.
    fn keep_receipt(&self, call: &Call, key: &str, receipt: &str) -> String {
        let mut receipt: Value = serde_json::from_str(receipt).unwrap_or_else(|_| json!({}));
        receipt["via"] = json!(call.to_name);
        let mut kept = receipt.clone();
        // As a sense's own receipt names it.
        kept["external_message_id"] = receipt["message_id"].clone();
        let now = self.clock.now_ms();
        let keep = |key: &str| self.store.record_sent_elsewhere(key, &kept, now).is_ok();
        if keep(key) && keep(&call.key) {
            self.forget(call);
        }
        receipt.to_string()
    }

    /// Forgets `call` once the other machine can't find it any more. Whether it can't.
    fn withdraw(&self, call: &Call) -> bool {
        let gone = self.take_back(&format!("{CALLS}{}/{}", call.to, call.id));
        if gone {
            self.forget(call);
        }
        gone
    }

    /// Whether nothing goes out through `sense` now, or that can't be read.
    fn paused(&self, sense: &str) -> bool {
        ["paused", &format!("paused:{sense}")]
            .iter()
            .any(|flag| self.store.flag(flag).unwrap_or(true))
    }

    /// The call made under `key`, or with the same words, that this session still has no receipt
    /// for.
    fn unanswered(&self, session: &str, key: &str, input: &Value) -> Option<Call> {
        let (session, now) = (abroad(session), self.clock.now_ms());
        let calls = self.store.list(KIND_CALLS).unwrap_or_default().into_iter();
        let mut calls = calls.filter_map(|r| serde_json::from_value::<Call>(r.body).ok());
        calls.find(|call| {
            let old = call.key != key && now.saturating_sub(call.at_ms) >= SAME_CALL;
            if old {
                self.forget(call);
            }
            !old && call.session == session && call.input == *input
        })
    }

    /// The machine a call with this `id` was left for before, by a machine whose turn this one
    /// has taken over. Fails when the remote can't be asked, once or, to `insist`, for as
    /// long as a call waits.
    fn left_before(
        &self,
        id: &str,
        insist: bool,
        cancel: &CancelToken,
    ) -> Result<Option<(String, String)>, String> {
        let any = format!("{CALLS}*/{id}");
        let (from, began) = (self.clock.now_ms(), std::time::Instant::now());
        let seen = loop {
            match self.calls_git(&["ls-remote", &self.place.remote, &any]) {
                Ok(seen) => break seen,
                Err(why) if !insist || self.waited(from, began) || self.ends(cancel) => {
                    return Err(why);
                }
                Err(_) => std::thread::sleep(LOOK_FOR_ANSWER),
            }
        };
        let machine = seen.split(CALLS).nth(1).and_then(|at| at.split('/').next());
        Ok(machine.map(|machine| {
            let peers = &lock(&self.state).peers;
            let name = peers.get(machine).map_or(machine, |p| &p.note.name);
            (machine.to_string(), name.to_string())
        }))
    }

    /// Whether a call waited as long as one does. The clock may be set back meanwhile.
    fn waited(&self, from: u64, began: std::time::Instant) -> bool {
        self.clock.now_ms().saturating_sub(from) >= WAIT
            || began.elapsed() >= Duration::from_millis(WAIT)
    }

    /// Whether whoever waits is to stop now.
    fn ends(&self, cancel: &CancelToken) -> bool {
        cancel.is_cancelled() || self.calls.stop.load(Ordering::SeqCst)
    }

    /// The call to leave, and whether another machine had left it before.
    #[allow(clippy::too_many_arguments)]
    fn new_call(
        &self,
        sense: &str,
        session: &str,
        trust: Trust,
        key: &str,
        input: &Value,
        now: u64,
        cancel: &CancelToken,
    ) -> Result<(Call, bool), NoReceipt> {
        // The same whichever machine asks, for one that takes over another's turn.
        let id = Sha256::digest(format!("{session}\n{key}"));
        let id: String = id[..16].iter().map(|b| format!("{b:02x}")).collect();
        let has = self.who_has(sense, now);
        let before = match self.left_before(&id, has.is_ok(), cancel) {
            Ok(before) => before,
            Err(why) if has.is_ok() => {
                return Err(NoReceipt::unknown(format!(
                    "The git remote can't be reached to see whether another machine left this \
                     message ({why})"
                )));
            }
            Err(_) => None,
        };
        let left_before = before.is_some();
        let (to, to_name) = before.map_or(has, Ok).map_err(NoReceipt::unsent)?;
        let call = Call {
            id,
            to,
            to_name,
            from: self.place.machine.clone(),
            session: abroad(session),
            trust,
            input: input.clone(),
            key: key.into(),
            at_ms: now,
            left_ms: now,
        };
        Ok((call, left_before))
    }

    /// The machine to send through, or why there is none.
    fn who_has(&self, sense: &str, now: u64) -> Result<(String, String), String> {
        let state = lock(&self.state);
        let cant_tell = if now.saturating_sub(state.read_ms) >= SILENT {
            Some(NOTES_OUT_OF_REACH)
        } else {
            (!state.unread.is_empty()).then_some(COPY_UNREADABLE)
        };
        let has = |p: &&Peer| p.note.senses.iter().any(|s| s == sense);
        let up = state.peers.values().filter(has).filter(|p| p.alive(now));
        let (able, old): (Vec<_>, Vec<_>) = up.partition(|p| p.note.takes_calls);
        if let Some(peer) = able
            .iter()
            .min_by_key(|p| place_in_line(&p.note.machine, sense))
        {
            return Ok((peer.note.machine.clone(), peer.note.name.clone()));
        }
        let here = format!("sense `{sense}` isn't connected on this machine");
        Err(if let Some(peer) = old.first() {
            format!(
                "{here}. {} has it, but its Ouro is too old to send for another machine; update it",
                peer.note.name
            )
        } else if let Some(why) = cant_tell {
            format!("{here}, and whether another of your machines has it can't be told: {why}")
        } else if let Some(peer) = state.peers.values().filter(has).max_by_key(|p| p.moved_ms) {
            format!(
                "{here}. {} had it and was last heard {} minutes ago",
                peer.note.name,
                now.saturating_sub(peer.moved_ms) / MINUTE
            )
        } else {
            format!("{here} or on any other of your machines")
        })
    }

    /// Makes each call left for this machine, and leaves its answer.
    pub fn make_calls(&self) {
        let Some(daemon) = self.calls.makes.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        let Some(calls) = self.fetch::<Call>(&format!("{CALLS}{}/", self.place.machine)) else {
            return;
        };
        lock(&self.calls.answers).retain(|(id, _), _| calls.iter().any(|c| c.id == *id));
        for call in calls {
            let this = (call.id.clone(), call.left_ms);
            let given = lock(&self.calls.answers).get(&this).cloned();
            let answer = match given {
                Some((_, true)) => continue,
                Some((answer, false)) => answer,
                None => {
                    let sense = call.input["sense"].as_str().unwrap_or_default().trim();
                    let host = daemon.sense_host();
                    let old = self.clock.now_ms().saturating_sub(call.left_ms);
                    let said = if old >= SILENT {
                        Err(format!("{} couldn't send this in time", self.place.name))
                    } else if host.as_ref().is_some_and(|h| h.is_connected(sense)) {
                        daemon.send_for_another(&call)
                    } else {
                        // It may only be connecting again.
                        continue;
                    };
                    // The journal outlives a restart, so it knows of every try, and of every
                    // hand-over to a turn running in that chat.
                    let untried = || {
                        let key = sent_key(&call.session, &call.id, &call.input)?;
                        let was_handed = host.as_ref()?.was_handed(sense, &key).ok()?;
                        let row = self.store.get_side_effect(&key).ok()?;
                        Some(!was_handed && row.is_none())
                    };
                    let said = said.map_err(|why| {
                        let why = why.trim_end_matches('.');
                        if untried() == Some(true) {
                            NoReceipt::unsent(why)
                        } else {
                            NoReceipt::unknown(why)
                        }
                    });
                    Answer {
                        id: call.id.clone(),
                        left_ms: call.left_ms,
                        said,
                    }
                }
            };
            let at = format!("{ANSWERS}{}/{}", call.from, call.id);
            let left = self.leave(&at, &answer).is_ok();
            lock(&self.calls.answers).insert(this, (answer, left));
        }
    }

    fn answer_to(&self, call: &Call) -> Option<Result<String, NoReceipt>> {
        let answers = self.fetch::<Answer>(&format!("{ANSWERS}{}/", self.place.machine));
        let mut answers = answers?.into_iter();
        let ours = |a: &Answer| a.id == call.id && (a.said.is_ok() || a.left_ms == call.left_ms);
        answers.find(ours).map(|a| a.said)
    }

    /// Drops a call that is over, and its answer.
    fn forget(&self, call: &Call) {
        if let Ok(Some(kept)) = self.store.get_record(KIND_CALLS, &call.id) {
            let _ = self
                .store
                .delete_record(KIND_CALLS, &call.id, kept.generation);
        }
        self.take_back(&format!("{ANSWERS}{}/{}", call.from, call.id));
        self.take_back(&format!("{CALLS}{}/{}", call.to, call.id));
    }

    /// Takes the ref `at` off the remote. Whether it is off.
    fn take_back(&self, at: &str) -> bool {
        let remote = &self.place.remote;
        self.calls_git(&["push", "-q", remote, &format!(":{at}")])
            .is_ok()
            || self
                .calls_git(&["ls-remote", remote, at])
                .is_ok_and(|refs| refs.is_empty())
    }

    /// Leaves `what` on the remote, sealed, at the ref `at`.
    fn leave(&self, at: &str, what: &impl Serialize) -> Result<(), String> {
        let key = key(&self.place.bundle).ok_or("state/copies.key can't be read")?;
        let text = seal(what, &key).ok_or("it can't be encrypted")?;
        let repo = self.calls_repo()?;
        let _git = lock(&self.calls.git);
        let tree = self.git_at(&repo, &["mktree"], Some(""), &self.calls.stop)?;
        let commit = self.git_at(
            &repo,
            &["commit-tree", &tree, "-F", "-"],
            Some(&text),
            &self.calls.stop,
        )?;
        let to = format!("+{commit}:{at}");
        self.git_at(
            &repo,
            &["push", "-q", &self.place.remote, &to],
            None,
            &self.calls.stop,
        )?;
        // At git's own default, which is off for the bundle's repositories.
        let tidy = ["-c", "gc.auto=6700", "gc", "--auto", "--prune=now", "-q"];
        let _ = self.git_at(&repo, &tidy, None, &self.calls.stop);
        Ok(())
    }

    /// What is on the remote under `prefix`, as far as it can be read.
    fn fetch<T: serde::de::DeserializeOwned>(&self, prefix: &str) -> Option<Vec<T>> {
        let refs = format!("+{prefix}*:{prefix}*");
        let remote = &self.place.remote;
        self.calls_git(&["fetch", "-q", "--prune", "--no-tags", remote, &refs])
            .ok()?;
        let key = key(&self.place.bundle)?;
        let listed = self.calls_git(&["for-each-ref", "--format=%(contents:subject)", prefix]);
        let listed = listed.ok()?;
        Some(listed.lines().filter_map(|l| unseal(l, &key)).collect())
    }

    fn calls_git(&self, args: &[&str]) -> Result<String, String> {
        let repo = self.calls_repo()?;
        let _git = lock(&self.calls.git);
        self.git_at(&repo, args, None, &self.calls.stop)
    }

    /// The calls' own repository, so a slow one never holds up the notes.
    fn calls_repo(&self) -> Result<PathBuf, String> {
        let repo = self.place.bundle.join("state/calls.git");
        let _git = lock(&self.calls.git);
        if !repo.join("HEAD").exists() {
            std::fs::create_dir_all(&repo).map_err(|e| e.to_string())?;
            self.git_at(&repo, &["init", "-q", "--bare"], None, &self.calls.stop)?;
        }
        Ok(repo)
    }

    /// Looks for calls until the copy stops.
    pub(super) fn look_for_calls(&self) {
        while !self.calls.stop.load(Ordering::SeqCst) {
            if !self.alone() {
                self.make_calls();
            }
            let looked = std::time::Instant::now();
            while looked.elapsed() < LOOK_FOR_CALLS && !self.calls.stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}
