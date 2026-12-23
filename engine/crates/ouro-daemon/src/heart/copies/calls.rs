//! Messages one machine sends through a sense that only another of the agent's machines has.
//!
//! The sending copy names the machine that has the sense and leaves the call for it on the
//! bundle's git remote, sealed like the notes. That machine makes the call as its own daemon
//! would, under the call's id, so making it twice sends once, and leaves the answer the same
//! way. Nothing is reserved: a machine that goes quiet gets the call taken back, and the sender
//! is told what isn't known.

use super::*;
use ouro_core::{CancelToken, Trust};
use std::collections::HashMap;

/// Calls for a machine are at `<CALLS><machine>/<id>`, answers for it at `<ANSWERS><machine>/<id>`.
const CALLS: &str = "refs/ouro/calls/";
const ANSWERS: &str = "refs/ouro/answers/";
/// The calls this copy hasn't had an answer to.
const KIND_CALLS: &str = "calls_to_copies";
/// How often a copy looks for calls: a person is waiting. Chosen by the author, 2026-12-23, by
/// judgement; one fetch of a few hundred bytes.
const LOOK_FOR_CALLS: Duration = Duration::from_secs(10);
const LOOK_FOR_ANSWER: Duration = Duration::from_secs(2);
/// The same words from the same session mean the same call while it has no answer. After a day
/// they are new: what an owed message counts as stale after, too.
const SAME_CALL: u64 = 24 * 60 * MINUTE;

/// A `send_message` for another machine to make.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub id: String,
    /// The machine that makes it, and what people call it.
    to: String,
    to_name: String,
    from: String,
    /// The session that sends and its machine's name, so it's never taken for one here.
    pub session: String,
    pub trust: Trust,
    pub input: Value,
    at_ms: u64,
    /// When it was last left for the other machine.
    left_ms: u64,
}

/// Why there is no receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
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
}

#[derive(Clone, Serialize, Deserialize)]
struct Answer {
    id: String,
    /// Which time it was asked: one that failed then says nothing of a later try.
    left_ms: u64,
    said: Result<String, String>,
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
    pub(super) fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// Whether this copy makes other copies' calls.
    pub(super) fn made_here(&self) -> bool {
        self.makes.get().is_some()
    }
}

impl Copies {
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

    /// Whether the agent has other machines to send through.
    pub fn has_others(&self) -> bool {
        let state = lock(&self.state);
        !state.peers.is_empty() || !state.unread.is_empty()
    }

    /// Sends `input`, a `send_message` call, through the machine that has `sense`, and returns
    /// what it said. `key` is the same for the same call made again.
    pub fn send_through_another(
        &self,
        sense: &str,
        session: &str,
        trust: Trust,
        key: &str,
        input: &Value,
        cancel: &CancelToken,
    ) -> Result<String, NoReceipt> {
        let session = format!("{session} on {}", self.place.name);
        let (mut call, asked_before) = self.call(sense, &session, trust, key, input)?;
        call.left_ms = self.clock.now_ms();
        if !asked_before {
            let body = serde_json::to_value(&call).map_err(NoReceipt::unsent)?;
            self.store
                .put_record(KIND_CALLS, &call.id, &body)
                .map_err(NoReceipt::unsent)?;
        }
        let at = format!("{CALLS}{}/{}", call.to, call.id);
        if let Err(why) = self.leave(&at, &call) {
            // A push that failed here may still have arrived there.
            let there = self.calls_git(&["ls-remote", &self.place.remote, &at]);
            if !asked_before && there.is_ok_and(|refs| refs.is_empty()) {
                self.forget(&call);
                return Err(NoReceipt::unsent(format!(
                    "{} has `{sense}`, but the message couldn't be handed to it ({why})",
                    call.to_name
                )));
            }
        }
        loop {
            if let Some(said) = self.answer_to(&call) {
                self.forget(&call);
                let said = said.map_err(|why| NoReceipt {
                    why,
                    never_sent: false,
                });
                return said.map(|receipt| match serde_json::from_str(&receipt) {
                    Ok(Value::Object(mut receipt)) => {
                        receipt.insert("via".into(), json!(call.to_name));
                        Value::Object(receipt).to_string()
                    }
                    _ => receipt,
                });
            }
            let now = self.clock.now_ms();
            let there = lock(&self.state)
                .peers
                .get(&call.to)
                .is_some_and(|p| p.alive(now));
            let given_up = cancel.is_cancelled() || self.calls.stop.load(Ordering::SeqCst);
            if !there || given_up {
                // Taken back, so it isn't sent hours from now.
                let _ = self.calls_git(&["push", "-q", &self.place.remote, &format!(":{at}")]);
                let how = if there {
                    "hadn't yet said"
                } else {
                    "went quiet before it said"
                };
                return Err(NoReceipt {
                    why: format!(
                        "{} has `{sense}` and {how} whether this went out, so it may have. \
                         Sending the same text again from this session asks about this one and \
                         doesn't send a second.",
                        call.to_name
                    ),
                    never_sent: false,
                });
            }
            std::thread::sleep(LOOK_FOR_ANSWER);
        }
    }

    /// The call to make: the one with the same words this session still has no answer to, or a
    /// new one for the machine that has `sense`. Also whether it was asked before.
    fn call(
        &self,
        sense: &str,
        session: &str,
        trust: Trust,
        key: &str,
        input: &Value,
    ) -> Result<(Call, bool), NoReceipt> {
        let now = self.clock.now_ms();
        let waiting = self.store.list(KIND_CALLS).map_err(NoReceipt::unsent)?;
        for call in waiting
            .into_iter()
            .filter_map(|r| serde_json::from_value::<Call>(r.body).ok())
        {
            if now.saturating_sub(call.at_ms) >= SAME_CALL {
                self.forget(&call);
            } else if call.session == session && call.input == *input {
                return Ok((call, true));
            }
        }
        let (to, to_name) = self.who_has(sense, now).map_err(NoReceipt::unsent)?;
        let id = Sha256::digest(format!("{}\n{to}\n{session}\n{key}", self.place.machine));
        let call = Call {
            id: id[..16].iter().map(|b| format!("{b:02x}")).collect(),
            to,
            to_name,
            from: self.place.machine.clone(),
            session: session.into(),
            trust,
            input: input.clone(),
            at_ms: now,
            left_ms: now,
        };
        Ok((call, false))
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

    /// Makes each call left for this machine, and leaves its answer. A copy that has stopped or
    /// gone quiet isn't waiting any more, so its calls are left alone.
    pub fn make_calls(&self) {
        let Some(daemon) = self.calls.makes.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        let mine = format!("{CALLS}{}/", self.place.machine);
        for call in self.fetch::<Call>(&mine) {
            let now = self.clock.now_ms();
            let waiting = lock(&self.state)
                .peers
                .get(&call.from)
                .is_some_and(|p| p.alive(now));
            if call.to != self.place.machine || !waiting {
                continue;
            }
            let this = (call.id.clone(), call.left_ms);
            let given = lock(&self.calls.answers).get(&this).cloned();
            let answer = match given {
                Some((_, true)) => continue,
                Some((answer, false)) => answer,
                None => {
                    let host = daemon.sense_host();
                    let sense = call.input["sense"].as_str().unwrap_or_default();
                    let said = if now.saturating_sub(call.left_ms) >= SILENT {
                        // Its sender may have given up without reaching the remote to say so.
                        Err(format!(
                            "{} couldn't send this within 3 minutes. An earlier try may have gone out.",
                            self.place.name
                        ))
                    } else if host.is_some_and(|h| h.is_connected(sense)) {
                        daemon.send_for_another(&call)
                    } else {
                        // It may only be connecting again.
                        continue;
                    };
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

    fn answer_to(&self, call: &Call) -> Option<Result<String, String>> {
        let answers = self.fetch::<Answer>(&format!("{ANSWERS}{}/", self.place.machine));
        let mut answers = answers.into_iter();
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
        let made = format!(":{CALLS}{}/{}", call.to, call.id);
        let answered = format!(":{ANSWERS}{}/{}", call.from, call.id);
        for gone in [made, answered] {
            let _ = self.calls_git(&["push", "-q", &self.place.remote, &gone]);
        }
        let _ = self.calls_git(&["gc", "-q", "--prune=now"]);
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
        Ok(())
    }

    /// What is on the remote under `prefix`, as far as it can be read.
    fn fetch<T: serde::de::DeserializeOwned>(&self, prefix: &str) -> Vec<T> {
        let refs = format!("+{prefix}*:{prefix}*");
        let remote = &self.place.remote;
        let fetched = self.calls_git(&["fetch", "-q", "--prune", "--no-tags", remote, &refs]);
        let Some(key) = fetched.ok().and_then(|_| key(&self.place.bundle)) else {
            return Vec::new();
        };
        let listed = self.calls_git(&["for-each-ref", "--format=%(contents:subject)", prefix]);
        let listed = listed.unwrap_or_default();
        listed.lines().filter_map(|l| unseal(l, &key)).collect()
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
