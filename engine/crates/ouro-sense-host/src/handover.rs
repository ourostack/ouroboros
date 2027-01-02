//! A message only one machine of the agent got, finished by another when that one goes quiet.
//!
//! Teams gives a message to one machine. While its turn is open there, the other copies are told
//! of it whole ([`Host::unfinished`]), with where its sense reaches the chat and which message of
//! the chat its answer is being written in. A copy that takes it over runs the same message under
//! the same key ([`Host::finish_for`]) and writes its answer in that same message, so an answer that
//! had arrived after all is replaced, never given twice. What went out another way can't be
//! replaced: the agent is told what that was, or that something may have gone.
//!
//! Only a sense that says how another machine reaches the chat ([`ROUTE_META`]) takes part.

use super::*;
use ouro_arc::HEARD_BY_EVERY_COPY;
use ouro_core::Alive;

/// The `transport_meta` key for where a sense reaches the chat, which its plugin on another
/// machine can use ([`method::TAKE_OVER`]).
pub const ROUTE_META: &str = "route";

/// How long an answer waits until the other copies can know where it is being written.
// 5 s: Ouroboros 2027-01-01, #6069, longer than most pushes, and an answer matters more than the
// small chance of a second one; guess, not measured
const TELL_LIMIT: Duration = Duration::from_secs(5);
const TELL_LOOK: Duration = Duration::from_millis(50);

/// How often an answer that another copy may be giving is asked about again.
const YIELD_LOOK: Duration = Duration::from_secs(1);

/// The most messages a copy tells of; the newest, as the older ones had their time.
const TOLD: u32 = 50;

/// The message a turn answers, which another copy can take over ([`Host::handed_over`]).
#[derive(Clone)]
pub struct HandedOver(Job);

impl HandedOver {
    pub fn key(&self) -> &str {
        self.0.message()
    }

    /// When the person sent it, by their service's clock.
    pub fn asked_ms(&self) -> u64 {
        self.0.params.sent_at
    }
}

/// A message whose turn is open, with what another copy needs to finish it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Unfinished {
    pub key: String,
    /// Its row in the inbound journal.
    pub payload: Value,
    #[serde(flatten)]
    pub so_far: SoFar,
}

/// What a copy had done about a message when it last told of it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SoFar {
    /// The message of the chat its answer is being written in, which can be written again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown: Option<String>,
    /// An answer was on its way as a message of its own, which can't.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sending: bool,
    /// What its turn, or another session beside it, sent the chat itself, and whether that is
    /// known to have arrived.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wrote: Vec<(String, bool)>,
}

/// A message taken over from another machine.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Left {
    /// The machine's name.
    name: String,
    #[serde(flatten)]
    so_far: SoFar,
}

impl Left {
    /// Whether the other machine may have said something, so this needs a turn of its own.
    pub(super) fn began(&self) -> bool {
        self.so_far != SoFar::default()
    }

    /// What the agent is told of it before the message.
    pub(super) fn brief(&self) -> String {
        let name = &self.name;
        let mut brief = format!(
            "[Your copy on {name} got this and went quiet before it was known to be answered. \
             Answer it here, whole. Only messages it sent other people may be listed: check before \
             you repeat what can't be undone.]"
        );
        for (text, arrived) in &self.so_far.wrote {
            let wrote = crate::runner::Wrote {
                by: String::new(),
                text: text.clone(),
                confirmed: *arrived,
            };
            let words = owed::sent_words(&wrote, false);
            brief.push_str(&format!("\n[It had sent them: {words}]"));
        }
        if self.so_far.shown.is_some() {
            brief.push_str("\n[Your answer takes the place of what it had begun to write.]");
        } else if self.so_far.sending {
            brief.push_str(
                "\n[Its answer was on its way, so they may have it already. Say first that this \
                 may be a repeat.]",
            );
        }
        brief
    }
}

/// How far the answer to a message is, as its own machine knows it.
#[derive(Debug, Default)]
pub(super) struct Showing {
    so_far: SoFar,
    /// When that last changed.
    since_ms: u64,
    /// How many messages its turn has sent the chat itself once its history has each one begun. A
    /// send that isn't there yet, or that failed without saying so, may be on its way.
    own_sends: usize,
}

impl Showing {
    /// As a message starts here: with what the machine it came from had shown.
    fn of(job: &Job) -> Self {
        Self {
            so_far: job
                .left
                .as_ref()
                .map(|l| l.so_far.clone())
                .unwrap_or_default(),
            since_ms: 0,
            own_sends: 0,
        }
    }
}

fn has_route(p: &InboundParams) -> bool {
    p.transport_meta[ROUTE_META].is_object()
}

/// Whether the message `key`, journaled as `payload`, is one another copy can finish.
fn can_be_handed_over(key: &str, payload: &Value) -> bool {
    let sense = payload["sense_id"].as_str().unwrap_or_default();
    payload["bound_approval"].is_null()
        && !HEARD_BY_EVERY_COPY.contains(&sense)
        && InboundParams::deserialize(&payload["params"]).is_ok_and(|p| {
            has_route(&p)
                && !relay::is_relay(&p.transport_meta)
                // Not one the host made of it, such as a try alone after a refusal.
                && inbound_key(sense, &p) == *key
                // The word on a card goes to the copy that asked.
                && !(p.content_blocks.iter())
                    .any(|b| matches!(b, ContentBlock::ApprovalAnswer { .. }))
        })
}

/// The turn whose words the send `key` carries: its answer, or a notice.
fn turn_of_send(key: &str) -> Option<&str> {
    match key.strip_prefix("out:") {
        Some(key) => Some(
            key.strip_suffix(":whole")
                .unwrap_or(key)
                .rsplit_once(':')?
                .0,
        ),
        None => Some(
            (key.strip_prefix("notice:")?.rsplit_once(':')?.0)
                .rsplit_once(':')?
                .0,
        ),
    }
}

impl Job {
    /// Whether another copy can take it over, or is the one it was taken over from.
    pub(super) fn is_handed_over(&self) -> bool {
        has_route(&self.params)
            && !relay::is_relay(&self.params.transport_meta)
            && !HEARD_BY_EVERY_COPY.contains(&self.sense_id.as_str())
    }

    /// The message it answers. A later try has a key of its own, which the other copies don't know.
    pub(super) fn message(&self) -> &str {
        ouro_arc::answers(&self.key)
    }

    /// Whether it ran here before, so another copy may have taken it over since.
    pub(super) fn is_own_again(&self) -> bool {
        self.ask_again
            && self.came_from.is_none()
            && self.is_handed_over()
            && !owed::is_owed_replay(&self.key)
    }
}

impl Host {
    /// The messages another copy is to finish should this machine go quiet now, oldest first.
    pub fn unfinished(&self, since_ms: u64) -> ouro_arc::Result<Vec<Unfinished>> {
        let mut open = self.inner.store.open_messages(since_ms, TOLD)?;
        open.retain(|(key, payload, _)| can_be_handed_over(key, payload));
        // Nor is a message answered whose answer was given up without knowing that it arrived.
        let known: HashSet<String> = open.iter().map(|(key, ..)| key.clone()).collect();
        let owed = self.inner.store.owed_inbound(since_ms)?;
        let owed = owed.into_iter().flat_map(|chat| chat.messages);
        open.extend(
            owed.map(|m| {
                let unsure = m.last_error.as_deref() == Some(ouro_arc::REPLY_UNCONFIRMED);
                (m.inbound_key, m.payload, unsure)
            })
            // And one taken over that failed here stays open, with what its turn did send.
            .filter(|(_, payload, unsure)| *unsure || !payload["came_from"].is_null())
            .filter(|(key, payload, _)| !known.contains(key) && can_be_handed_over(key, payload)),
        );
        {
            let active = lock(&self.inner.active_keys);
            lock(&self.inner.showing).retain(|key, _| {
                active.iter().any(|on| ouro_arc::answers(on) == key)
                    || open.iter().any(|(open, ..)| open == key)
            });
        }
        let told = open.into_iter().map(|(key, payload, sending)| {
            let wrote = self.wrote_to(&key, &payload);
            let showing = lock(&self.inner.showing);
            let own = showing.get(&key).is_some_and(|s| s.own_sends > wrote.len());
            let mut so_far = showing
                .get(&key)
                .map(|s| s.so_far.clone())
                // After a restart only the one it came from can say.
                .or_else(|| {
                    serde_json::from_value::<Left>(payload["left"].clone())
                        .ok()
                        .map(|l| l.so_far)
                })
                .unwrap_or_default();
            drop(showing);
            so_far.sending |= own || sending && so_far.shown.is_none();
            let wrote = wrote.into_iter().map(|w| (w.text, w.confirmed));
            so_far.wrote.extend(wrote);
            so_far.wrote.extend(self.sent_past_turn(&key));
            Unfinished {
                key,
                payload,
                so_far,
            }
        });
        Ok(told.collect())
    }

    /// Takes over `left` from the machine `from`, called `name`. It is held until this copy knows
    /// it is the one to answer. False when its sense isn't connected here; once taken in, asking
    /// again changes nothing.
    pub fn finish_for(&self, left: Unfinished, from: &str, name: &str) -> Result<bool, String> {
        let Unfinished {
            key,
            mut payload,
            so_far,
        } = left;
        let sense_id = payload["sense_id"].as_str().unwrap_or_default().to_string();
        if !self.is_connected(&sense_id) {
            return Ok(false);
        }
        let mut p = InboundParams::deserialize(&payload["params"]).map_err(|e| e.to_string())?;
        // Its files are on that machine.
        let files = std::mem::take(&mut p.attachments);
        if !files.is_empty() {
            let names = files.iter().map(|a| a.name.as_deref().unwrap_or(&a.mime));
            let names = names.collect::<Vec<_>>().join(", ");
            // Owed-message recovery needs the notice, but a hand-off quotes only the original.
            payload["original_block_count"] = json!(p.content_blocks.len());
            p.content_blocks.push(ContentBlock::Text {
                text: format!("[It came with files that can't be opened here: {names}]"),
            });
        }
        payload["params"] = serde_json::to_value(&p).map_err(|e| e.to_string())?;
        payload["came_from"] = json!(from);
        payload["left"] = json!(Left {
            name: name.into(),
            so_far
        });
        let event = InboundEvent {
            transport: &p.transport,
            idempotency_key: &key,
            payload: &payload,
        };
        let recorded = self.inner.store.record_inbound(&event, self.now());
        if !matches!(
            recorded.map_err(|e| e.to_string())?,
            InboundOutcome::Fresh { .. }
        ) {
            return Ok(true);
        }
        if let Err(e) = self.inner.store.note_taken_over(&key, self.now()) {
            self.alert("taken_over_not_noted", &key, &e.to_string());
        }
        self.emit(
            "message_taken_over",
            Level::Info,
            &[("key", json!(key)), ("from", json!(from))],
        );
        let turn = ReplayTurn {
            inbound_key: key,
            transport: p.transport.clone(),
            payload,
            attempts: 0,
            last_started_ms: None,
            last_error: None,
            machine_id: None,
        };
        if let Some(job) = self.replay_job(&sense_id, turn) {
            self.replay(job);
        }
        Ok(true)
    }

    /// Tells the sense where the chat of a message taken over is, which it needs for anything there.
    pub(super) fn reach_chat(&self, job: &Job, link: &SenseLink) {
        self.take_over(job, link, "", None);
    }

    /// Has the first words of `ctx`'s turn, the stream `stream`, go in the message the other machine
    /// had begun.
    pub(super) fn go_on_in_place(&self, ctx: &Ctx<'_>, stream: &str) {
        if self.goes_on_in_place(ctx) {
            let shown = ctx.job.left.as_ref().and_then(|l| l.so_far.shown.clone());
            self.take_over(ctx.job, ctx.link, stream, shown);
        }
    }

    fn take_over(&self, job: &Job, link: &SenseLink, stream: &str, message: Option<String>) {
        if job.left.is_none() {
            return;
        }
        let p = &job.params;
        let asked = TakeOverParams {
            transport: p.transport.clone(),
            conversation_id: p.conversation_id.clone(),
            route: p.transport_meta[ROUTE_META].clone(),
            stream_id: stream.into(),
            message_id: message,
        };
        if let Err(e) = link.request(method::TAKE_OVER, &asked, SEND_TIMEOUT) {
            self.alert("take_over_failed", &job.key, &e.to_string());
        }
    }

    /// Whether the first words of `ctx`'s turn go in a message another machine had begun.
    pub(super) fn goes_on_in_place(&self, ctx: &Ctx<'_>) -> bool {
        let left = ctx.job.left.as_ref();
        left.is_some_and(|l| l.so_far.shown.is_some()) && ctx.sent == 0 && ctx.notices == 0
    }

    /// The message another machine had begun, for the first words of `ctx`'s turn to go in.
    pub(super) fn place_to_go_on(&self, ctx: &Ctx<'_>) -> Option<String> {
        self.goes_on_in_place(ctx).then(|| super::stream_id(ctx))
    }

    /// A turn that another copy can take over began, or said something: the others are told soon.
    pub(super) fn tell_soon(&self, job: &Job) {
        if let Some(copies) = self.inner.copies.get().filter(|_| job.is_handed_over()) {
            copies.tell();
        }
    }

    /// The answer of `job` is on screen in the message `id` and still being written there.
    pub(super) fn now_shown(&self, job: &Job, id: &str) {
        if id.is_empty() || !job.is_handed_over() {
            return;
        }
        {
            let mut showing = lock(&self.inner.showing);
            let now = showing
                .entry(job.message().into())
                .or_insert_with(|| Showing::of(job));
            if now.since_ms != 0 && now.so_far.shown.as_deref() == Some(id) {
                return;
            }
            now.so_far.shown = Some(id.into());
            now.since_ms = self.now();
        }
        self.tell_soon(job);
    }

    /// That message is finished, with `text` in it, and more may come in another.
    pub(super) fn shown_whole_message(&self, job: &Job, text: &str) {
        let mut showing = lock(&self.inner.showing);
        let now = showing
            .entry(job.message().into())
            .or_insert_with(|| Showing::of(job));
        now.so_far.shown = None;
        now.so_far.sending = false;
        now.so_far.wrote.push((text.into(), true));
        now.since_ms = self.now();
    }

    /// Before the answer of `job` is whole in the chat, has the other copies know where, and hears
    /// them after that: one that takes over then writes it there, or says that it may be a repeat,
    /// and of two that are on it at once, at least one knows of the other.
    pub(super) fn tell_first(&self, job: &Job, kind: OutboundKind) {
        if !job.is_handed_over() {
            return;
        }
        let since = {
            let mut showing = lock(&self.inner.showing);
            let now = showing
                .entry(job.message().into())
                .or_insert_with(|| Showing::of(job));
            if kind == OutboundKind::Message || now.so_far.shown.is_none() {
                now.so_far.sending = true;
                now.since_ms = self.now();
            }
            now.since_ms
        };
        self.tell_and_hear(since);
    }

    /// Waits until the others can know how things stood here at `since`, and were heard after.
    fn tell_and_hear(&self, since: u64) {
        let Some(copies) = self.inner.copies.get() else {
            return;
        };
        let began = Instant::now();
        if !copies.told_since(since) {
            copies.tell();
        }
        while !copies.told_since(since) && began.elapsed() < TELL_LIMIT {
            if self.inner.closed.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(TELL_LOOK);
        }
    }

    /// What other sessions sent the chat past the stuck turn of the message `key`, and whether it
    /// is known to have arrived. It may answer the message or not, so the message stays open.
    fn sent_past_turn(&self, key: &str) -> Vec<(String, bool)> {
        let question = super::side::question(ouro_arc::answers(key));
        let sends = lock(&self.inner.direct_answers).clone();
        let of_it =
            |send: &super::DirectAnswer| send.direct && send.question.as_deref() == Some(question);
        let sent = sends.into_iter().filter(of_it).filter_map(|send| {
            match self.answer_status(&send.key) {
                Ok(Some("receipt")) => {
                    let arrived = !self.arrival_unknown(&send.key).unwrap_or(true);
                    Some((send.text, arrived))
                }
                Ok(Some("attempted" | "unknown")) | Err(_) => Some((send.text, false)),
                Ok(_) => None,
            }
        });
        sent.collect()
    }

    /// Whether this copy may show an answer to `job`: not while another may be giving it.
    pub(super) fn may_show(&self, job: &Job) -> bool {
        let copies = self.inner.copies.get().filter(|_| job.is_handed_over());
        copies.is_none_or(|c| {
            // A later try gives way to the message's own machine until the last moment, and words
            // that are out can't be taken back.
            let gives_way = owed::is_owed_replay(&job.key) && job.left.is_some();
            !gives_way
                && c.noted_lately()
                && c.still_mine(job.message(), job.left.is_some()) == Say::Act
        })
    }

    /// Whether another copy answered `job`, asked just before its answer goes out. Waits for as
    /// long as one is on it.
    pub(super) fn taken_over(&self, job: &Job) -> bool {
        self.taken_over_unless(job, &|| false).unwrap_or(false)
    }

    /// The same, or `None` when this host closed or `stops` said so before the other was done.
    fn taken_over_unless(&self, job: &Job, stops: &dyn Fn() -> bool) -> Option<bool> {
        let Some(copies) = self.inner.copies.get().filter(|_| job.is_handed_over()) else {
            return Some(false);
        };
        let stops = || self.inner.closed.load(Ordering::SeqCst) || stops();
        if owed::is_owed_replay(&job.key) {
            return self.owed_to_other(copies.as_ref(), job, &stops);
        }
        let chat = conv_key(&job.params.transport, &job.params.conversation_id);
        let looking = self.inner.looks.join(Looker::Chat(chat));
        loop {
            let look = looking.begin();
            match copies.still_mine(&job.key, job.left.is_some()) {
                Say::Act => return Some(false),
                Say::Wait if stops() => return None,
                Say::Wait => {
                    looking.end(look);
                    std::thread::sleep(YIELD_LOOK);
                }
                Say::Done => {
                    lock(&self.inner.given_way).insert(job.key.clone());
                    self.heard_elsewhere(&job.key);
                    self.answers_no_other(&job.key);
                    self.emit(
                        "answered_by_another_copy",
                        Level::Info,
                        &[("key", json!(job.key))],
                    );
                    return Some(true);
                }
            }
        }
    }

    /// Whether the turn `key` left its answer to another copy.
    pub(super) fn gave_way(&self, key: &str) -> bool {
        lock(&self.inner.given_way).contains(key)
    }

    /// The turn `key` sends an answer after all: the machine it had given way to is gone again.
    pub(super) fn answers_itself(&self, key: &str) {
        lock(&self.inner.given_way).remove(key);
        let store = &self.inner.store;
        if owed::is_owed_replay(key) && store.gave_way(key).unwrap_or(false) {
            self.note_gave_way(key, false);
        }
    }

    /// Saved at once: this program may stop before the turn ends.
    fn note_gave_way(&self, key: &str, gave_way: bool) {
        if let Err(e) = (self.inner.store).note_gave_way(key, gave_way, self.now()) {
            self.alert("turn_not_settled", key, &e.to_string());
        }
    }

    /// The later try `job` ends having left its message to the machine that came from. It stays
    /// owed here, should that machine go again.
    pub(super) fn note_left_to_home(&self, job: &Job) {
        let why = "left to the machine it came from";
        self.note_gave_way(&job.key, true);
        if let Err(e) = self.inner.store.note_turn_error(&job.key, why) {
            self.alert("turn_not_settled", &job.key, &e.to_string());
        }
        self.note_tried(&job.key, &job.sense_id, false);
    }

    /// Whether this copy tries the owed message of `job` again now. After a takeover that failed,
    /// its own machine answers it once that is back. This copy says that it is trying, hears the
    /// others and then looks for that machine; that one says it is back, hears the others and waits
    /// for a try under way. Whichever spoke last has heard the other, so never do both send.
    pub(super) fn owed_to_me(&self, copies: &dyn Copies, job: &Job) -> Say {
        let message = job.message();
        let payload = self.payload_of(message);
        let Some(payload) = payload.filter(|payload| can_be_handed_over(message, payload)) else {
            if !copies.done(&job.key) {
                return Say::Act;
            }
            // Before it is noted as answered there, which would end it here too.
            let say = self.preserve_approval_decision(&job.key, Say::Done);
            if say != Say::Done {
                return say;
            }
            // This message alone: another of its chat may still wait, which this try was never shown.
            if let Err(e) = self.inner.store.note_peer_answered(message, self.now()) {
                self.alert("turn_not_settled", &job.key, &e.to_string());
            }
            return Say::Done;
        };
        let home = payload["came_from"].as_str();
        let say = copies.still_mine(message, home.is_some());
        if say == Say::Done {
            self.answered_there(&job.key);
        } else if home.is_some_and(|home| copies.is_up(home, &job.sense_id)) {
            return Say::Done;
        }
        say
    }

    /// Whether another copy is to answer, or answered, the owed message of `job`, asked just before
    /// its answer goes out.
    fn owed_to_other(
        &self,
        copies: &dyn Copies,
        job: &Job,
        stops: &dyn Fn() -> bool,
    ) -> Option<bool> {
        self.tell_and_hear(self.now());
        loop {
            match self.owed_to_me(copies, job) {
                Say::Act => return Some(false),
                Say::Done => {
                    self.answers_no_other(&job.key);
                    // What it was about to send isn't on its way after all.
                    if let Some(now) = lock(&self.inner.showing).get_mut(job.message()) {
                        let left = job.left.as_ref();
                        now.so_far.sending = left.is_some_and(|l| l.so_far.sending);
                    }
                    // Not an answer of this turn's own, however the turn goes on.
                    self.note_gave_way(&job.key, true);
                    lock(&self.inner.given_way).insert(job.key.clone());
                    self.heard_elsewhere(job.message());
                    self.emit(
                        "left_to_another_copy",
                        Level::Info,
                        &[("key", json!(job.key))],
                    );
                    return Some(true);
                }
                Say::Wait if stops() => return None,
                Say::Wait => std::thread::sleep(YIELD_LOOK),
            }
        }
    }

    /// What the other copies' notes say of the send `key` of a turn one of them can have taken over.
    pub(super) fn says_of_handed_over(&self, key: &str) -> Say {
        let turn = turn_of_send(key).map(ouro_arc::answers);
        let turn = turn.filter(|turn| self.may_be_others(turn));
        let Some((turn, copies)) = turn.zip(self.inner.copies.get()) else {
            return Say::Act;
        };
        let taken = self.inner.store.is_taken_over(turn).unwrap_or(false);
        copies.still_mine(turn, taken)
    }

    /// Whether the turn `key` answers a message another copy can finish. Any other sense's sends
    /// wait for nobody.
    pub(super) fn may_be_others(&self, key: &str) -> bool {
        self.payload_of(key)
            .is_some_and(|payload| can_be_handed_over(key, &payload))
    }

    fn payload_of(&self, key: &str) -> Option<Value> {
        let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
        self.recall_payload(sql, &[key])
    }

    /// Whether the send `key`, about to be tried again, is left because another copy answered.
    pub(super) fn left_to_other(&self, key: &str) -> bool {
        let turn = turn_of_send(key);
        let Some(turn) = turn.filter(|turn| self.may_be_others(ouro_arc::answers(turn))) else {
            return false;
        };
        loop {
            match self.may_resend(key) {
                Say::Act => return false,
                Say::Done => {
                    if lock(&self.inner.active_keys).contains(turn) {
                        lock(&self.inner.given_way).insert(turn.into());
                    }
                    return true;
                }
                Say::Wait if self.inner.closed.load(Ordering::SeqCst) => return false,
                Say::Wait => std::thread::sleep(YIELD_LOOK),
            }
        }
    }

    fn opening_of(&self, token: &CancelToken) -> Option<Job> {
        lock(&self.inner.convs).running.values().find_map(|conv| {
            let mailbox = conv.turn.mailbox.as_ref()?;
            let here = mailbox.token.shares_mailbox(token);
            here.then(|| conv.turn.opening.clone())
        })
    }

    /// What the turn that runs on `token` answers, if another copy can take that over.
    pub fn handed_over(&self, token: &CancelToken) -> Option<HandedOver> {
        let job = self.opening_of(token).filter(Job::is_handed_over);
        job.map(HandedOver)
    }

    /// Before the turn that answers `on` writes to somebody else: waits while another copy, which
    /// took the message over when this one went quiet, is at work on it. Whether that one finished
    /// it, so that this turn has nothing left to tell anybody. `None` when the turn, which runs on
    /// `token`, or this host was stopped first.
    pub fn finished_elsewhere(&self, on: &HandedOver, token: &CancelToken) -> Option<bool> {
        // However long the other takes, this turn isn't stuck.
        let _open = token.alive_while(Alive::WaitingFor("your copy on another machine"));
        let finished = self.taken_over_unless(&on.0, &|| token.is_cancelled())?;
        if !finished {
            self.answers_itself(&on.0.key);
        }
        Some(finished)
    }

    /// Whether the message `on` is still for this copy to answer, as far as it knows now.
    pub fn is_still_here(&self, on: &HandedOver) -> bool {
        let copies = self.inner.copies.get();
        copies.is_none_or(|c| c.still_mine(on.key(), on.0.left.is_some()) == Say::Act)
    }

    /// Waits until the other copies can know how things stand here now, and were heard after.
    pub fn hear_the_others(&self) {
        self.tell_and_hear(self.now());
    }

    /// Before the turn that runs on `token` writes to its own chat with a tool: has the other copies
    /// know, and refuses it once one of them answered.
    pub fn before_own_send(
        &self,
        token: &CancelToken,
        sense_id: &str,
        conversation_id: &str,
    ) -> Result<(), String> {
        let job = self.opening_of(token).filter(|job| {
            job.sense_id == sense_id && job.params.conversation_id == conversation_id
        });
        let Some(job) = job.filter(Job::is_handed_over) else {
            return Ok(());
        };
        let payload = json!({ "sense_id": job.sense_id, "params": job.params });
        let wrote = self.wrote_to(job.message(), &payload).len();
        let since = self.now();
        {
            let mut showing = lock(&self.inner.showing);
            let now = showing
                .entry(job.message().into())
                .or_insert_with(|| Showing::of(&job));
            now.own_sends = now.own_sends.max(wrote) + 1;
            now.since_ms = since;
        }
        self.tell_and_hear(since);
        if !self.taken_over(&job) {
            self.answers_itself(&job.key);
            return Ok(());
        }
        if let Some(now) = lock(&self.inner.showing).get_mut(job.message()) {
            now.own_sends = now.own_sends.saturating_sub(1);
        }
        Err(
            "not sent: your copy on another machine has answered this message meanwhile, or is \
             answering it, so the person gets that answer. End this turn without writing to them."
                .into(),
        )
    }
}
