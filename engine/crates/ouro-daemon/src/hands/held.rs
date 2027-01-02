//! Messages one of the agent's sessions left for a busy chat that came back to it unsent, because
//! someone wrote there first ([`crate::sense_bridge`] starts the turn that has one).
//!
//! That turn may send, change or drop it. What it sends there goes under a key that names the
//! message, so the journal lists every try, also from a run that a restart cut off. A new send
//! goes only once the turn has seen how each of those stands now: otherwise a receipt that comes
//! late, or a crash in the middle of a send, would have the person told twice.

use crate::Daemon;
use crate::heart::copies::{Copies, For, KIND_CALLS, at_home};
use crate::nerves::friction;
use ouro_arc::ArcStore;
use ouro_core::{CancelToken, Trust};
pub(crate) use ouro_sense_host::relay::MOVED_ON;
use ouro_sense_host::relay::{BACK_ONCE, HELD_BACK, HELD_END, HELD_TOLD, HELD_WRITER};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

/// Kept when the turn that has a message back stops for an approval ([`ArcStore::record_held`]):
/// the session it runs in.
const WAITS: &str = "waits";
/// Kept of such an approval, by its own id, before it is used: the task that brought the message.
const ASKED_BY: &str = "asked-by";
/// Kept once it is on record that nobody answered that approval.
const UNANSWERED: &str = "unanswered";
/// Kept when that turn ended without a sure send and the message's writer is on another machine:
/// what to tell it, until [`HELD_TOLD`] is kept too.
const TELL: &str = "tell";

/// How long a writer's machine may stay unknown after a start, or after the message ended, before
/// it goes on record that the writer couldn't be told.
/// 10 minutes: Claude 2026-12-27, a start learns of the other machines with its first git fetch,
/// and one that is only restarting is back by then; guess, not measured
const UNKNOWN_FOR_MS: u64 = 10 * 60 * 1000;

/// How a send for a returned message stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stands {
    Went,
    /// The turn running in that chat was given it to say.
    Handed,
    /// A peer's refusal left delivery to its durable retry loop.
    Queued,
    Going,
    Unsure,
    Failed,
}

impl Stands {
    fn said(self) -> &'static str {
        match self {
            Self::Went => "it went out",
            Self::Handed => "the turn running there has it to say, or it goes out after that turn",
            Self::Queued => "it is queued; the peer retry loop owns how it ends",
            Self::Going => "it is still going out",
            Self::Unsure => "it may have arrived, and nothing sends it again",
            Self::Failed => "it certainly didn't go out",
        }
    }
}

/// One send for a returned message, as the journal has it.
struct Sent {
    key: String,
    text: String,
    stands: Stands,
    at_ms: u64,
    attempt: u32,
}

/// The returned message a session's turn has.
struct Back {
    /// Which [`HeldMessages::begin`] this is from.
    run: u64,
    id: String,
    sense: String,
    conversation_id: String,
    /// How the turn was last told each send stands, by key.
    shown: BTreeMap<String, Stands>,
    sending: bool,
}

/// The returned messages turns have now, and who asked for calls made here for other machines.
#[derive(Default)]
pub(crate) struct HeldMessages {
    /// By session, the running turn's last. There are two for a moment when an approval is
    /// answered before the turn that asked for it is over.
    back: Mutex<HashMap<String, Vec<Back>>>,
    runs: AtomicU64,
    /// The machine that left each call, by the call's id, and whether it is a send for a returned
    /// message.
    callers: Mutex<HashMap<String, (String, bool)>>,
    /// When this process started to send: a send under way since before then has no one waiting
    /// for it any more.
    since_ms: OnceLock<u64>,
    /// Whether every writer on another machine has been told ([`Self::tell_writers`]).
    all_told: AtomicBool,
    telling: Mutex<()>,
}

/// A send for a returned message, while it goes out. Dropped, its turn has seen how it went.
pub(crate) struct Sending<'a> {
    held: &'a HeldMessages,
    session: String,
    run: u64,
    key: String,
    shown: Option<Stands>,
}

impl Sending<'_> {
    pub(crate) fn refused(&mut self) {
        self.shown = Some(Stands::Failed);
    }

    pub(crate) fn shown(&mut self, receipt: &Value) {
        self.shown = Some(if receipt["handed"] == true || receipt["handed"] == 1 {
            Stands::Handed
        } else if receipt["queued"] == true {
            Stands::Queued
        } else if crate::hands::outbound_record::is_unconfirmed(receipt) {
            Stands::Unsure
        } else {
            Stands::Went
        });
    }
}

impl Drop for Sending<'_> {
    fn drop(&mut self) {
        let mut back = lock(&self.held.back);
        let runs = back.get_mut(&self.session).into_iter().flatten();
        let Some(back) = runs.into_iter().find(|back| back.run == self.run) else {
            return;
        };
        back.sending = false;
        if let Some(shown) = self.shown {
            back.shown.insert(self.key.clone(), shown);
        }
    }
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The session that has the history of what `session` did: a sub-agent's is its parent's, and a
/// side turn's its chat's.
pub(crate) fn owner(session: &str) -> &str {
    let mut own = session;
    while let Some((parent, child)) = own.rsplit_once("/sub-") {
        // `sub-<number>` or `sub-<time>-<hex>`; a folder can be called `sub-` something too.
        let (number, hex) = child.split_once('-').unwrap_or((child, "0"));
        if number.is_empty()
            || !number.bytes().all(|b| b.is_ascii_digit())
            || !hex.bytes().all(|b| b.is_ascii_hexdigit())
        {
            break;
        }
        own = parent;
    }
    own.strip_suffix("#side").unwrap_or(own)
}

/// What `call_id` is called in the key of a send for the returned message `id`.
fn marked(id: &str, call_id: &str) -> String {
    format!("{BACK_ONCE}{id}-{}", call_id.trim())
}

/// What `call_id`, a call another machine left here to send a message its turn has back, is called
/// in the key it goes out under here. Whoever asks later whether it went must use the same.
pub(crate) fn returned(call_id: &str) -> String {
    format!("{BACK_ONCE}{call_id}")
}

/// The same for a call that turn `turn` made, when that turn has a message back.
pub(crate) fn call_of(turn: &str, call_id: &str) -> Option<String> {
    Some(marked(task_of(turn)?.strip_prefix(MOVED_ON)?, call_id))
}

/// The task whose turn `turn` is, when that brings a message back.
pub(crate) fn task_of(turn: &str) -> Option<&str> {
    let task = turn.strip_prefix("scheduled:")?.rsplit_once(':')?.0;
    task.starts_with(MOVED_ON).then_some(task)
}

/// Reports that no turn could judge the message task `task` brought back: nobody else knows.
pub(crate) fn report_open(
    root: &Path,
    task: &str,
    session: &str,
    why: &str,
    now_ms: u64,
) -> Result<(), String> {
    let open = friction::Report {
        component: "sense_host".into(),
        severity: "high".into(),
        symptom: "A message that came back unsent still waits: no turn could judge it".into(),
        fingerprint: Some(task.into()),
        evidence: Some(format!("Task `{task}`: {why}")),
        suggested_fix: Some(format!(
            "Read task `{task}` with `list_scheduled_tasks`, then send the message or let it go."
        )),
        board: None,
    };
    friction::record(root, open, session, now_ms).map(|_| ())
}

/// Keeps that the turn of `session` with the message task `task` brought back waits for an
/// approval.
pub(crate) fn waits(
    store: &ArcStore,
    task: &str,
    session: &str,
    now_ms: u64,
) -> ouro_arc::Result<()> {
    match task.strip_prefix(MOVED_ON) {
        Some(id) => store.record_held(id, WAITS, &json!(session), now_ms),
        None => Ok(()),
    }
}

/// Keeps that the approval `checkpoint` is one that the turn asked for which task `task` gave its
/// message back.
pub(crate) fn asked_by(
    store: &ArcStore,
    checkpoint: &str,
    task: &str,
    now_ms: u64,
) -> ouro_arc::Result<()> {
    store.record_held(checkpoint, ASKED_BY, &json!(task), now_ms)
}

/// Whether a turn that had a message back asked for the approval `checkpoint`, once one was
/// decided or ran out.
pub(crate) fn is_asked(store: &ArcStore, checkpoint: &str) -> ouro_arc::Result<bool> {
    Ok(store.held(checkpoint, ASKED_BY)?.is_some())
}

/// The id and name of the machine the message `id` was written on, when it is known here now.
fn writer_machine(
    store: &ArcStore,
    copies: Option<&Copies>,
    id: &str,
) -> Result<Option<(String, String)>, String> {
    let kept = store.held(id, HELD_WRITER);
    let kept = kept.map_err(|e| e.to_string())?.unwrap_or_default();
    let machines = copies.map(Copies::session_machines).unwrap_or_default();
    let on = (machines.into_iter()).find(|m| Some(&m.machine[..]) == kept["machine"].as_str());
    Ok(on.map(|m| (m.machine, m.name)))
}

/// Leaves `guidance` in `session`, which wrote the message `id` on another machine.
pub(crate) fn tell_abroad(
    store: &ArcStore,
    copies: Option<&Copies>,
    id: &str,
    from: &str,
    session: &str,
    guidance: &str,
    cancel: &CancelToken,
) -> Result<(), String> {
    let (Some(copies), Some((machine, name))) = (copies, writer_machine(store, copies, id)?) else {
        return Err("the machine its writer is on isn't known here now".into());
    };
    let input = json!({"session": owner(session), "guidance": guidance});
    let there = (&machine[..], &name[..]);
    let (tool, trust) = (For::SteerSession, Trust::Family);
    (copies.in_session_on(tool, there, "", from, trust, &input, cancel))
        .map(|_| ())
        .map_err(|e| e.why)
}

impl HeldMessages {
    /// Whether a writer on another machine may still have to be told how its message ended. Says
    /// so once, until another ends.
    pub(crate) fn has_news(&self) -> bool {
        !self.all_told.swap(true, Ordering::SeqCst)
    }

    /// Tells the writers on other machines whose returned message ended here without a sure send.
    /// One that can't be told is put on record. Waits for those machines to answer. What is left
    /// over is tried again.
    pub(crate) fn tell_writers(&self, daemon: &Daemon) -> Result<(), String> {
        let _one_at_a_time = lock(&self.telling);
        let store = daemon.arc_store().map_err(|e| e.to_string());
        let ids = store.and_then(|store| {
            let ids = store.held_with(TELL, HELD_TOLD);
            Ok((ids.map_err(|e| e.to_string())?, store))
        });
        let told = ids.and_then(|(ids, store)| {
            // One that fails holds up no other.
            let each = ids.iter().map(|id| self.tell_writer(daemon, &store, id));
            let all: Vec<_> = each.collect();
            all.into_iter().try_fold(true, |all, told| Ok(all && told?))
        });
        if !matches!(told, Ok(true)) {
            self.all_told.store(false, Ordering::SeqCst);
        }
        told.map(|_| ())
    }

    /// Tells the writer of the message `id`, or puts it on record. False when that has to wait.
    fn tell_writer(&self, daemon: &Daemon, store: &ArcStore, id: &str) -> Result<bool, String> {
        let failed = |e: ouro_arc::ArcError| e.to_string();
        // Its turn may run again until its end is kept.
        if store.held(id, HELD_END).map_err(failed)?.is_none() {
            return Ok(false);
        }
        let tell = store.held(id, TELL).map_err(failed)?.unwrap_or_default();
        let field = |name: &str| tell[name].as_str().unwrap_or_default();
        let (from, to, guidance) = (field("from"), field("to"), field("guidance"));
        let (copies, now) = (daemon.copies(), daemon.clock().now_ms());
        let since = *self.since_ms.get_or_init(|| now);
        let since = since.max(tell["at_ms"].as_u64().unwrap_or_default());
        if now.saturating_sub(since) < UNKNOWN_FOR_MS
            && writer_machine(store, copies, id)?.is_none()
        {
            return Ok(false);
        }
        let told = tell_abroad(store, copies, id, from, to, guidance, &CancelToken::new());
        let now = daemon.clock().now_ms();
        if let Err(why) = &told {
            let evidence = format!("Session `{to}`, {why}:\n\n{guidance}");
            let untold = friction::Report {
                component: "sense_host".into(),
                severity: "high".into(),
                symptom: "A message wasn't sent, and the session that wrote it may not know".into(),
                fingerprint: Some(format!("dropped-untold-{id}")),
                evidence: Some(daemon.redactor().redact(&evidence)),
                suggested_fix: None,
                board: None,
            };
            friction::record(daemon.bundle().root(), untold, from, now)?;
        }
        let told = if told.is_ok() { to } else { "on record" };
        (store.record_held(id, HELD_TOLD, &json!(told), now)).map_err(failed)?;
        Ok(true)
    }

    /// Reports, once each, the returned messages whose turn stopped for an approval that nobody
    /// answered in time: that turn never goes on.
    pub(crate) fn report_unanswered(
        &self,
        store: &ArcStore,
        root: &Path,
        now_ms: u64,
    ) -> Result<(), String> {
        let failed = |e: ouro_arc::ArcError| e.to_string();
        let waiting = store.held_with(WAITS, HELD_END).map_err(failed)?;
        let asked = match waiting[..] {
            [] => return Ok(()),
            _ => store.list_approvals(Some(now_ms)).map_err(failed)?,
        };
        for id in waiting {
            let session = store.held(&id, WAITS).map_err(failed)?.unwrap_or_default();
            let session = session.as_str().unwrap_or_default();
            if asked.iter().any(|cp| cp.session_id == session)
                || (lock(&self.back).values().flatten()).any(|back| back.id == id)
                || store.held(&id, UNANSWERED).map_err(failed)?.is_some()
            {
                continue;
            }
            let why = "it stopped for an approval, and that is no longer open";
            report_open(root, &format!("{MOVED_ON}{id}"), session, why, now_ms)?;
            (store.record_held(&id, UNANSWERED, &json!(true), now_ms)).map_err(failed)?;
        }
        Ok(())
    }

    /// Notes that this process sends from now on.
    pub(crate) fn started(&self, now_ms: u64) {
        self.since_ms.get_or_init(|| now_ms);
    }

    /// Notes that a turn of `session` starts with the message task `task` brings back, having seen
    /// nothing yet of what an earlier run sent for it. An unowned send that run left going out is
    /// marked unsure; a peer retry's durable grant still owns its outcome. The number
    /// returned is for [`Self::end`]. None while the session has another one back, unless it
    /// `goes_on` after an approval: that turn has the session, whatever is about to start there.
    pub(crate) fn begin(
        &self,
        store: &ArcStore,
        task: &str,
        session: &str,
        goes_on: bool,
        now_ms: u64,
    ) -> ouro_arc::Result<Option<u64>> {
        let run = self.runs.fetch_add(1, Ordering::Relaxed);
        let Some(id) = task.strip_prefix(MOVED_ON) else {
            return Ok(Some(run));
        };
        let Some(kept) = store.held(id, HELD_BACK)? else {
            return Ok(Some(run));
        };
        let since = *self.since_ms.get_or_init(|| now_ms);
        for sent in sends(store, id)? {
            if sent.stands == Stands::Going && sent.at_ms < since {
                // Unless a sense that came back has just taken it up again.
                store.expire_attempt(&sent.key, sent.attempt, now_ms)?;
            }
        }
        let field = |name: &str| kept[name].as_str().unwrap_or_default().to_string();
        let back = Back {
            run,
            id: id.into(),
            sense: field("sense"),
            conversation_id: field("conversation_id"),
            shown: BTreeMap::new(),
            sending: false,
        };
        let mut all = lock(&self.back);
        let runs = all.entry(session.into()).or_default();
        if !runs.is_empty() && !goes_on {
            return Ok(None);
        }
        runs.push(back);
        Ok(Some(run))
    }

    /// Notes that the turn task `task` started in `session` as `run` is over. If it `ended`, what became of
    /// the message is kept: sent, handed to the chat's own turn, not confirmed, or dropped, with the turn's `why`.
    pub(crate) fn end(
        &self,
        store: &ArcStore,
        task: &str,
        session: &str,
        run: u64,
        ended: Option<&str>,
        now_ms: u64,
    ) -> ouro_arc::Result<()> {
        let Some(id) = task.strip_prefix(MOVED_ON) else {
            return Ok(());
        };
        // Kept before the session lets go of it: in between, it would look like one whose turn
        // never goes on ([`Self::report_unanswered`]).
        let kept = ended.map_or(Ok(()), |why| self.settle(store, id, session, why, now_ms));
        let mut all = lock(&self.back);
        if let Some(runs) = all.get_mut(session) {
            runs.retain(|back| back.run != run);
            if runs.is_empty() {
                all.remove(session);
            }
        }
        kept
    }

    /// Keeps what became of the message `id`, whose turn in `session` ended with `why`.
    fn settle(
        &self,
        store: &ArcStore,
        id: &str,
        session: &str,
        why: &str,
        now_ms: u64,
    ) -> ouro_arc::Result<()> {
        let sent = sends(store, id)?;
        let any = |which: &[Stands]| sent.iter().any(|sent| which.contains(&sent.stands));
        let end = if any(&[Stands::Went]) {
            json!({"outcome": "sent", "by": session})
        } else if any(&[Stands::Handed]) {
            json!({"outcome": "handed", "by": session})
        } else if any(&[Stands::Queued]) {
            json!({"outcome": "queued", "by": session})
        } else if any(&[Stands::Unsure, Stands::Going]) {
            json!({"outcome": "not confirmed", "by": session})
        } else {
            json!({"outcome": "dropped", "by": session, "why": why})
        };
        let became = match end["outcome"].as_str() {
            Some("dropped") => "wasn't sent",
            Some("not confirmed") => "may not have arrived, and nothing sends it again",
            _ => return store.record_held(id, HELD_END, &end, now_ms),
        };
        let back = store.held(id, HELD_BACK)?.unwrap_or_default();
        let field = |name: &str| back[name].as_str().unwrap_or_default();
        if let Some(writer) = at_home(field("from")) {
            // The reason can quote the chat, and the writer is another session.
            let why = ouro_core::redact::hide_link_keys(why);
            let guidance = format!(
                "Your message for `{}` {became}. Someone wrote there first, so a turn on this \
                 machine judged it again.\n\n> {}\n\nWhat that turn said: {why}",
                field("conversation_id"),
                field("text").trim().replace('\n', "\n> "),
            );
            let tell =
                json!({"from": session, "to": writer, "guidance": guidance, "at_ms": now_ms});
            store.record_held(id, TELL, &tell, now_ms)?;
            store.record_held(id, HELD_END, &end, now_ms)?;
            self.all_told.store(false, Ordering::SeqCst);
            return Ok(());
        }
        store.record_held(id, HELD_END, &end, now_ms)
    }

    /// What to call `call_id` in the key of a send from `session`, when that is for the message
    /// its turn has back.
    pub(crate) fn call(&self, session: &str, sense: &str, chat: &str, id: &str) -> Option<String> {
        let back = lock(&self.back);
        let back = back.get(owner(session))?.last()?;
        let there = back.sense == sense && back.conversation_id == chat;
        there.then(|| marked(&back.id, id))
    }

    /// Lets the send `key` for a returned message go, or says why nothing is sent. The same call
    /// made again always goes on: the journal answers it.
    pub(crate) fn sending<'a>(
        &'a self,
        store: &'a ArcStore,
        session: &str,
        key: &str,
    ) -> Result<Option<Sending<'a>>, String> {
        if !key.contains(BACK_ONCE) {
            return Ok(None);
        }
        let session = owner(session);
        let mut all = lock(&self.back);
        let Some(back) = all.get_mut(session).and_then(|runs| runs.last_mut()) else {
            return Ok(None);
        };
        let sent = sends(store, &back.id)
            .map_err(|e| format!("nothing was sent: could not read what went before it: {e}"))?;
        if sent.iter().any(|sent| sent.key == key) {
            return Ok(None);
        }
        if back.sending
            || sent
                .iter()
                .any(|sent| matches!(sent.stands, Stands::Going | Stands::Queued))
        {
            let how = sent
                .iter()
                .find(|sent| sent.stands == Stands::Queued)
                .map_or("another message for this one is still going out", |sent| {
                    sent.stands.said()
                });
            return Err(format!(
                "nothing was sent: {how}. Wait for how it ends, then judge again."
            ));
        }
        let news: Vec<&Sent> = (sent.iter())
            .filter(|sent| back.shown.get(&sent.key) != Some(&sent.stands))
            .collect();
        if !news.is_empty() {
            let said: Vec<String> = (news.iter())
                .map(|sent| {
                    let text = sent.text.trim().replace('\n', "\n> ");
                    format!("> {text}\n\n{}.", sent.stands.said())
                })
                .collect();
            let said = said.join("\n\n");
            for sent in &sent {
                back.shown.insert(sent.key.clone(), sent.stands);
            }
            return Err(format!(
                "nothing was sent. You didn't know yet how this stands, sent before for the same \
                 message:\n\n{said}\n\nIf they still need more, send it now."
            ));
        }
        back.sending = true;
        Ok(Some(Sending {
            held: self,
            session: session.into(),
            run: back.run,
            key: key.into(),
            shown: None,
        }))
    }

    /// Keeps which machine left the call `id`, whose send there has the key `key`, while it is made
    /// here.
    pub(crate) fn called_by(&self, id: &str, machine: &str, key: &str) {
        let caller = (machine.into(), key.contains(BACK_ONCE));
        lock(&self.callers).insert(id.into(), caller);
    }

    pub(crate) fn call_over(&self, id: &str) {
        lock(&self.callers).remove(id);
    }

    /// The machine that left the call `id`, and whether it is a send for a returned message.
    pub(crate) fn caller(&self, id: &str) -> Option<(String, bool)> {
        lock(&self.callers).get(id).cloned()
    }
}

/// Every send made for the returned message `id`, oldest first.
fn sends(store: &ArcStore, id: &str) -> ouro_arc::Result<Vec<Sent>> {
    // Each as one JSON list, whole however long it is.
    let ask = |sql: String| {
        let found = store.find_payload(&sql, &[])?.unwrap_or_default();
        Ok::<_, ouro_arc::ArcError>(found.as_array().cloned().unwrap_or_default())
    };
    // `id` is the hex of a hash.
    let made = ask(format!(
        "SELECT json_group_array(json_object('key', key, 'digest', digest, 'status', status, 'at', at, 'tries', tries, 'text', text, 'handed', handed, 'receipt', json(receipt))) \
         FROM (SELECT j.idempotency_key AS key, j.digest AS digest, j.status AS status, \
         j.attempted_at_ms AS at, j.attempts AS tries, coalesce(json_extract(p.payload, '$.text'), '') AS text, \
         json_extract(j.receipt, '$.handed') AS handed, json(j.receipt) AS receipt \
         FROM side_effect_journal j \
         LEFT JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key \
         WHERE j.idempotency_key GLOB 'tool:send_message:*:{BACK_ONCE}{id}-*' ORDER BY at, key)"
    ))?;
    let text = |row: &Value, name: &str| row[name].as_str().unwrap_or_default().to_string();
    let mut all: Vec<Sent> = (made.iter())
        .map(|row| {
            let key = text(row, "key");
            let attempt = (row["tries"].as_u64())
                .and_then(|tries| tries.try_into().ok())
                .unwrap_or_default();
            let mut stands = match row["status"].as_str() {
                // Another machine's receipt can be that it gave the words to a turn there.
                Some("receipt") if row["handed"] == 1 => Stands::Handed,
                Some("receipt") if row["receipt"]["queued"] == true => Stands::Queued,
                Some("receipt")
                    if crate::hands::outbound_record::is_unconfirmed(&row["receipt"]) =>
                {
                    Stands::Unsure
                }
                Some("receipt") => Stands::Went,
                Some("attempted") => Stands::Going,
                Some("cleared") => Stands::Failed,
                _ => Stands::Unsure,
            };
            if stands == Stands::Going
                && store
                    .peer_wait(&text(row, "digest"))?
                    .is_some_and(|wait| wait.key == key && wait.attempt == attempt)
            {
                stands = Stands::Queued;
            }
            Ok(Sent {
                key,
                text: text(row, "text"),
                stands,
                at_ms: row["at"].as_u64().unwrap_or_default(),
                attempt,
            })
        })
        .collect::<ouro_arc::Result<Vec<_>>>()?;
    let handed = ask(format!(
        "SELECT json_group_array(json_object('key', key, 'text', text, 'open', open)) FROM (\
         SELECT substr(idempotency_key, instr(idempotency_key, ':relay:') + 7) AS key, \
         json_extract(payload, '$.params.content_blocks[0].text') AS text, \
         coalesce((SELECT t.status IN ('pending', 'running') FROM turn_attempts t \
         WHERE t.inbound_key = idempotency_key), 1) AS open \
         FROM inbound_journal WHERE idempotency_key GLOB '*:relay:tool:send_message:*:{BACK_ONCE}{id}-*' \
         ORDER BY seq)"
    ))?;
    for row in handed {
        let key = text(&row, "key");
        if let Some(sent) = all.iter_mut().find(|sent| sent.key == key) {
            // That try failed, but the host still has the words and tries again.
            if sent.stands == Stands::Failed && row["open"] == 1 {
                sent.stands = Stands::Handed;
            }
        } else {
            let framed = text(&row, "text");
            let said = framed
                .split_once('\n')
                .map_or(&framed[..], |(_, said)| said);
            all.push(Sent {
                key,
                text: said.into(),
                stands: Stands::Handed,
                at_ms: 0,
                attempt: 0,
            });
        }
    }
    // One left for another machine that hasn't said how it went: only the call says so.
    let mark = format!(":{BACK_ONCE}{id}-");
    for call in store.list(KIND_CALLS)? {
        let key = text(&call.body, "key");
        if key.contains(&mark) && all.iter().all(|sent| sent.key != key) {
            all.push(Sent {
                text: text(&call.body["input"], "text"),
                key,
                stands: Stands::Unsure,
                at_ms: call.body["at_ms"].as_u64().unwrap_or_default(),
                attempt: 0,
            });
        }
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_arc::SideEffectAttempt;

    const TASK: &str = "moved-on-ab12";
    const WRITER: &str = "cli:here";
    const LINK: &str = "https://plans.example/s/Zk3vQ9xLw2RtY7uBn5Hd8KpC/week";

    /// A store with message `ab12` back from chat `c1`.
    fn with_one_back(dir: &std::path::Path) -> ArcStore {
        with_one_back_from(dir, "", "imessage")
    }

    fn with_one_back_from(dir: &std::path::Path, from: &str, sense: &str) -> ArcStore {
        let store = ArcStore::open(&dir.join("ouro.db")).unwrap();
        let kept = json!({"sense": sense, "conversation_id": "c1", "from": from});
        store.record_held("ab12", HELD_BACK, &kept, 1).unwrap();
        store
    }

    /// The key of the turn's send `call`, which says so.
    fn key(held: &HeldMessages, call: &str) -> String {
        let sense = lock(&held.back)[WRITER].last().unwrap().sense.clone();
        let marked = held.call(WRITER, &sense, "c1", call).unwrap();
        format!("tool:send_message:{WRITER}:{marked}:00")
    }

    fn begin(held: &HeldMessages, store: &ArcStore, now: u64) -> u64 {
        (held.begin(store, TASK, WRITER, false, now).unwrap()).expect("no other one back")
    }

    fn attempt(store: &ArcStore, key: &str, text: &str, at: u64) {
        let payload = json!({"text": text});
        let send = SideEffectAttempt {
            idempotency_key: key,
            action: "outbound",
            digest: "d",
            supports_idempotency: true,
            can_reconcile: false,
        };
        (store.begin_side_effect_with_payload(&send, &payload, None, at)).unwrap();
    }

    fn refused(held: &HeldMessages, store: &ArcStore, key: &str) -> String {
        match held.sending(store, WRITER, key) {
            Err(why) => why,
            Ok(_) => panic!("{key} may go"),
        }
    }

    fn outcome(held: &HeldMessages, store: &ArcStore) -> Value {
        let run = lock(&held.back)[WRITER].last().unwrap().run;
        (held.end(
            store,
            TASK,
            WRITER,
            run,
            Some(&format!("no use now: {LINK}")),
            90,
        ))
        .unwrap();
        store.held("ab12", HELD_END).unwrap().unwrap()["outcome"].clone()
    }

    #[test]
    fn only_a_send_to_its_own_chat_is_made_for_a_returned_message() {
        let dir = tempfile::tempdir().unwrap();
        let store = with_one_back(dir.path());
        let held = HeldMessages::default();
        assert_eq!(held.call(WRITER, "imessage", "c1", "s1"), None);
        assert!(
            held.begin(&store, "remind-1", WRITER, false, 5)
                .unwrap()
                .is_some()
        );
        assert!(
            held.begin(&store, "moved-on-unknown", WRITER, false, 5)
                .unwrap()
                .is_some()
        );
        assert_eq!(held.call(WRITER, "imessage", "c1", "s1"), None);
        begin(&held, &store, 5);
        assert!(
            held.begin(&store, TASK, WRITER, false, 5)
                .unwrap()
                .is_none(),
            "one at a time"
        );
        let marked = Some("back-once-ab12-s1".to_string());
        assert_eq!(held.call(WRITER, "imessage", "c1", "s1"), marked);
        // What a sub-agent of the turn sends there is for it too.
        let sub = format!("{WRITER}/sub-1");
        assert_eq!(held.call(&sub, "imessage", "c1", "s1"), marked);
        assert_eq!(call_of(&format!("scheduled:{TASK}:77"), "s1"), marked);
        assert_eq!(call_of("scheduled:remind-1:77", "s1"), None);
        assert_eq!(held.call(WRITER, "imessage", "c2", "s1"), None);
        assert_eq!(held.call(WRITER, "teams", "c1", "s1"), None);
        assert!(
            held.sending(&store, WRITER, "tool:send_message:x")
                .unwrap()
                .is_none()
        );
        assert_eq!(outcome(&held, &store), "dropped");
        assert_eq!(held.call(WRITER, "imessage", "c1", "s1"), None);
        // A turn that didn't end settles nothing.
        assert!(
            held.end(&store, "remind-1", WRITER, 0, Some("x"), 6)
                .is_ok()
        );
        assert!(store.held("1", HELD_END).unwrap().is_none());
    }

    /// The first run dies in the middle of a send. The next one can't send other words before it
    /// knows of the first, nor again when the first one's receipt turns up.
    #[test]
    fn a_new_send_waits_until_the_turn_knows_how_the_last_one_stands() {
        let dir = tempfile::tempdir().unwrap();
        let store = with_one_back(dir.path());
        let died = HeldMessages::default();
        begin(&died, &store, 5);
        let first = key(&died, "s1");
        attempt(&store, &first, "Which train?", 6);
        let held = HeldMessages::default();
        begin(&held, &store, 20);
        let second = key(&held, "s2");
        let why = refused(&held, &store, &second);
        assert!(
            why.contains("Which train?") && why.contains("may have arrived"),
            "{why}"
        );
        // The same call again is the journal's to answer.
        assert!(held.sending(&store, WRITER, &first).unwrap().is_none());
        store
            .record_receipt(&first, &json!({"message_id": "m1"}), 21)
            .unwrap();
        let why = refused(&held, &store, &second);
        assert!(why.contains("it went out"), "{why}");
        let mut going = held.sending(&store, WRITER, &second).unwrap();
        assert!(going.is_some(), "it knows now");
        assert!(refused(&held, &store, &key(&held, "s3")).contains("still going out"));
        attempt(&store, &second, "Which platform?", 22);
        store
            .record_receipt(&second, &json!({"message_id": "m2"}), 23)
            .unwrap();
        going.as_mut().unwrap().shown(&json!({"message_id": "m2"}));
        drop(going);
        // It saw how its own send went, so nothing is news.
        assert!(
            held.sending(&store, WRITER, &key(&held, "s3"))
                .unwrap()
                .is_some()
        );
        assert_eq!(outcome(&held, &store), "sent");
    }

    #[test]
    fn a_send_this_process_still_makes_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let store = with_one_back(dir.path());
        let held = HeldMessages::default();
        let run = begin(&held, &store, 5);
        attempt(&store, &key(&held, "s1"), "Which train?", 6);
        held.end(&store, TASK, WRITER, run, None, 7).unwrap();
        assert!(
            store.held("ab12", HELD_END).unwrap().is_none(),
            "still open"
        );
        begin(&held, &store, 8);
        let why = refused(&held, &store, &key(&held, "s2"));
        assert!(why.contains("still going out"), "{why}");
        assert_eq!(outcome(&held, &store), "not confirmed");
    }

    /// Sense recovery can take up a send again before this process first has a message back.
    #[test]
    fn a_send_taken_up_since_the_start_is_still_going_out() {
        let dir = tempfile::tempdir().unwrap();
        let store = with_one_back(dir.path());
        let held = HeldMessages::default();
        held.started(5);
        attempt(
            &store,
            "tool:send_message:cli:here:back-once-ab12-s1:00",
            "Which?",
            6,
        );
        begin(&held, &store, 9);
        assert!(refused(&held, &store, &key(&held, "s2")).contains("still going out"));
    }

    #[test]
    fn a_busy_peer_retry_survives_a_returned_turns_approval_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = with_one_back_from(dir.path(), "", "a2a");
        let held = HeldMessages::default();
        let run = begin(&held, &store, 5);
        let first = key(&held, "s1");
        let payload = json!({"transport": "a2a", "conversation_id": "c1", "text": "Which train?"});
        let send = SideEffectAttempt {
            idempotency_key: &first,
            action: "sense.outbound",
            digest: "d",
            supports_idempotency: false,
            can_reconcile: true,
        };
        store
            .begin_side_effect_with_payload(&send, &payload, None, 6)
            .unwrap();
        let wait = ouro_arc::PeerWait {
            key: first.clone(),
            digest: "d".into(),
            attempt: 1,
            machine: store.machine(),
            due_ms: 8,
            until_ms: 100,
            from_session: Some(WRITER.into()),
            may_have_arrived: false,
        };
        let notice = store.wake_task(
            ouro_arc::PeerWait::notice_id(&wait.digest),
            "Tell if the peer stays busy".into(),
            "The peer did not accept the message".into(),
            "friend",
            wait.until_ms,
        );
        store.wait_for_peer(&wait, &notice, 6).unwrap();
        let stored = store
            .get_side_effect_and_payload(&first)
            .unwrap()
            .1
            .unwrap();
        held.end(&store, TASK, WRITER, run, None, 7).unwrap();
        drop(held);
        drop(store);

        let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
        let held = HeldMessages::default();
        held.started(20);
        held.begin(&store, TASK, WRITER, true, 20).unwrap().unwrap();
        assert_eq!(
            store.get_side_effect(&first).unwrap().unwrap().status,
            ouro_arc::SideEffectStatus::Attempted
        );
        assert_eq!(store.peer_wait(&wait.digest).unwrap(), Some(wait.clone()));
        assert!(refused(&held, &store, &key(&held, "s2")).contains("queued"));
        let clock = ouro_core::exec::ManualClock::new(20);
        assert!(
            store
                .claim_peer_retry(&wait, &stored, "The retry may have arrived", &clock)
                .unwrap()
        );
        assert!(
            !store
                .claim_peer_retry(&wait, &stored, "The retry may have arrived", &clock)
                .unwrap()
        );
        store
            .record_receipt(&first, &json!({"delivered": true, "message_id": "m1"}), 21)
            .unwrap();
        assert!(refused(&held, &store, &key(&held, "s2")).contains("it went out"));
        assert!(
            held.sending(&store, WRITER, &key(&held, "s2"))
                .unwrap()
                .is_some()
        );
        assert_eq!(outcome(&held, &store), "sent");
    }

    #[test]
    fn a_queued_send_result_does_not_hide_its_later_delivery_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let store = with_one_back_from(dir.path(), "", "a2a");
        let held = HeldMessages::default();
        begin(&held, &store, 5);
        let first = key(&held, "s1");
        let mut sending = held.sending(&store, WRITER, &first).unwrap().unwrap();
        attempt(&store, &first, "Which train?", 6);
        sending.shown(&json!({"delivered": false, "queued": true}));
        store
            .record_receipt(&first, &json!({"delivered": true, "message_id": "m1"}), 7)
            .unwrap();
        drop(sending);
        assert!(refused(&held, &store, &key(&held, "s2")).contains("it went out"));
        assert!(
            held.sending(&store, WRITER, &key(&held, "s2"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_queued_remote_send_is_not_called_delivered_or_abandoned() {
        let dir = tempfile::tempdir().unwrap();
        let store = with_one_back_from(dir.path(), &crate::heart::copies::abroad(WRITER), "a2a");
        let held = HeldMessages::default();
        begin(&held, &store, 5);
        store
            .record_sent_elsewhere(
                &key(&held, "s1"),
                &json!({"delivered": false, "queued": true}),
                6,
            )
            .unwrap();
        assert_eq!(outcome(&held, &store), "queued");
        assert!(store.held("ab12", TELL).unwrap().is_none());
    }

    #[test]
    fn a_sub_agents_messages_belong_to_the_session_above_it() {
        for (session, own) in [
            ("cli:here", "cli:here"),
            ("cli:here/sub-1/sub-2", "cli:here"),
            ("teams:a#side", "teams:a"),
            ("cli:/work/sub-way/x", "cli:/work/sub-way/x"),
            ("cli:/work/sub-way", "cli:/work/sub-way"),
            ("cli:/work/sub-way/sub-1766-0af3", "cli:/work/sub-way"),
        ] {
            assert_eq!(owner(session), own);
        }
    }

    #[test]
    fn a_send_that_certainly_failed_counts_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = with_one_back(dir.path());
        let held = HeldMessages::default();
        begin(&held, &store, 5);
        let first = key(&held, "s1");
        let mut going = held.sending(&store, WRITER, &first).unwrap().unwrap();
        attempt(&store, &first, "Which train?", 6);
        store.clear_side_effect(&first, 7).unwrap();
        going.refused();
        drop(going);
        let next = held.sending(&store, WRITER, &key(&held, "s2")).unwrap();
        assert!(next.is_some());
        drop(next);
        assert_eq!(outcome(&held, &store), "dropped");
    }

    #[test]
    fn a_hand_off_already_shown_to_the_writer_is_not_news() {
        for handed in [json!(true), json!(1)] {
            let dir = tempfile::tempdir().unwrap();
            let store = with_one_back(dir.path());
            let held = HeldMessages::default();
            begin(&held, &store, 5);
            let first = key(&held, "s1");
            let mut sending = held.sending(&store, WRITER, &first).unwrap().unwrap();
            attempt(&store, &first, "Which train?", 6);
            let receipt = json!({"handed": handed});
            store.record_receipt(&first, &receipt, 7).unwrap();
            sending.shown(&receipt);
            drop(sending);
            assert!(
                held.sending(&store, WRITER, &key(&held, "s2"))
                    .unwrap()
                    .is_some()
            );
            assert_eq!(outcome(&held, &store), "handed");
        }
    }

    #[test]
    fn an_unconfirmed_remote_receipt_is_reported_as_uncertain_to_its_writer() {
        for receipt in [
            json!({"confirmed": false}),
            json!({"delivered_at": ouro_sense_sdk::DELIVERY_UNCONFIRMED}),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let writer = "cli:peer";
            let store = with_one_back_from(
                dir.path(),
                &crate::heart::copies::abroad(writer),
                "imessage",
            );
            let held = HeldMessages::default();
            begin(&held, &store, 5);
            let first = key(&held, "s1");
            attempt(&store, &first, "Which train?", 6);
            store.record_receipt(&first, &receipt, 7).unwrap();
            assert_eq!(outcome(&held, &store), "not confirmed");
            let tell = store.held("ab12", TELL).unwrap().unwrap();
            assert_eq!(tell["to"], writer);
            assert!(
                tell["guidance"]
                    .as_str()
                    .unwrap()
                    .contains("may not have arrived")
            );
            assert!(held.has_news());
        }
    }

    #[test]
    fn a_receipt_after_the_send_result_is_still_news() {
        let dir = tempfile::tempdir().unwrap();
        let store = with_one_back(dir.path());
        let held = HeldMessages::default();
        begin(&held, &store, 5);
        let first = key(&held, "s1");
        let mut sending = held.sending(&store, WRITER, &first).unwrap().unwrap();
        attempt(&store, &first, "Which train?", 6);
        store.quarantine_side_effect(&first, 7).unwrap();
        sending.shown(&json!({"confirmed": false}));
        store
            .record_receipt(&first, &json!({"message_id": "m1"}), 8)
            .unwrap();
        drop(sending);
        assert!(refused(&held, &store, &key(&held, "s2")).contains("it went out"));
    }

    /// The sense refused it, but it was handed to a chat and the host still tries. The turn hears
    /// that before it can send other words, until the host has given it up.
    #[test]
    fn a_refused_send_the_host_still_tries_counts_as_handed() {
        let dir = tempfile::tempdir().unwrap();
        let store = with_one_back(dir.path());
        let held = HeldMessages::default();
        begin(&held, &store, 5);
        let first = key(&held, "s1");
        let relayed = format!("imessage:imessage:relay:{first}");
        let payload = json!({"params": {"content_blocks": [{"text": "[from x]\nWhich train?"}]}});
        let event = ouro_arc::InboundEvent {
            transport: "imessage",
            idempotency_key: &relayed,
            payload: &payload,
        };
        store.record_inbound(&event, 6).unwrap();
        attempt(&store, &first, "Which train?", 6);
        store.clear_side_effect(&first, 7).unwrap();
        let second = key(&held, "s2");
        for running in [false, true] {
            if running {
                store.begin_turn(&relayed, 3, 8).unwrap();
            }
            assert_eq!(sends(&store, "ab12").unwrap()[0].stands, Stands::Handed);
        }
        let why = refused(&held, &store, &second);
        assert!(why.contains("goes out after that turn"), "{why}");
        store.fail_turn(&relayed, "refused", 0).unwrap();
        assert_eq!(sends(&store, "ab12").unwrap()[0].stands, Stands::Failed);
        assert_eq!(outcome(&held, &store), "dropped");
    }

    /// The other machine was asked to send it and hasn't said how that went, so only the call it was
    /// left tells of it.
    #[test]
    fn a_send_another_machine_has_not_answered_for_is_unsure() {
        let dir = tempfile::tempdir().unwrap();
        let store = with_one_back(dir.path());
        let held = HeldMessages::default();
        begin(&held, &store, 5);
        let left = json!({"key": key(&held, "s1"), "input": {"text": "Which train?"}, "at_ms": 6});
        store.put_record(KIND_CALLS, "call", &left).unwrap();
        let why = refused(&held, &store, &key(&held, "s2"));
        assert!(
            why.contains("Which train?") && why.contains("may have arrived"),
            "{why}"
        );
        assert_eq!(outcome(&held, &store), "not confirmed");
    }

    #[test]
    fn a_send_another_machine_gave_to_a_turn_is_not_called_sent() {
        for (receipt, became) in [
            (json!({"handed": true, "via": "mini"}), "handed"),
            (json!({"delivered": true, "via": "mini"}), "sent"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = with_one_back(dir.path());
            let held = HeldMessages::default();
            begin(&held, &store, 5);
            let key = key(&held, "s1");
            store.record_sent_elsewhere(&key, &receipt, 6).unwrap();
            assert_eq!(outcome(&held, &store), became);
        }
    }

    #[test]
    fn a_writer_on_another_machine_is_told_unless_it_surely_went_out() {
        for (sent, tells) in [(None, true), (Some(false), true), (Some(true), false)] {
            let dir = tempfile::tempdir().unwrap();
            let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
            let kept = json!({"sense": "imessage", "conversation_id": "c1",
                "from": "cli:here on another machine", "text": "Which train?"});
            store.record_held("ab12", HELD_BACK, &kept, 1).unwrap();
            let held = HeldMessages::default();
            begin(&held, &store, 5);
            assert!(held.has_news() && !held.has_news(), "once after a start");
            if let Some(arrived) = sent {
                let key = key(&held, "s1");
                attempt(&store, &key, "Which train?", 6);
                if arrived {
                    let receipt = json!({"message_id": "m1"});
                    store.record_receipt(&key, &receipt, 7).unwrap();
                }
            }
            outcome(&held, &store);
            assert_eq!(held.has_news(), tells, "{sent:?}");
            let tell = store.held("ab12", TELL).unwrap();
            assert_eq!(tell.is_some(), tells, "{sent:?}");
            if let Some(tell) = tell {
                assert_eq!(tell["to"], "cli:here");
                let said = tell["guidance"].as_str().unwrap();
                assert!(said.contains("Which train?") && said.contains("no use now"));
                assert_eq!(said.contains("wasn't sent"), sent.is_none(), "{said}");
                assert!(!said.contains(LINK), "{said}");
            }
        }
    }

    /// An approval can be answered before the run that asked for it is over. That run's end then
    /// takes nothing from the turn that goes on.
    #[test]
    fn a_turn_that_goes_on_keeps_its_message_when_the_run_before_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let store = with_one_back(dir.path());
        let held = HeldMessages::default();
        let first = begin(&held, &store, 5);
        let on = held.begin(&store, TASK, WRITER, true, 6).unwrap().unwrap();
        held.end(&store, TASK, WRITER, first, None, 7).unwrap();
        assert!(held.call(WRITER, "imessage", "c1", "s1").is_some());
        assert_eq!(held.begin(&store, TASK, WRITER, false, 8).unwrap(), None);
        (held.end(&store, TASK, WRITER, on, Some("no use now"), 9)).unwrap();
        assert!(held.call(WRITER, "imessage", "c1", "s1").is_none());
        assert!(store.held("ab12", HELD_END).unwrap().is_some());
    }
}
