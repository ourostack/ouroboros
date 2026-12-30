//! What a person gets once the model refused the turn their message was in.
//!
//! A provider's safety check stops a turn for anything in it: the message, the chat's earlier
//! messages, or what the agent was told of its other sessions. Which one isn't said, and it is
//! often a false alarm. So the same model gets the message once more by itself, whole and as they
//! wrote it ([`AfterRefusal::Alone`]). If that is refused too, one last turn, which isn't shown the
//! message, says that it couldn't be read ([`AfterRefusal::Unread`]). The host's own notice
//! ([`crate::runner::REFUSAL_REPLY`]) is left for when that fails as well. No other model answers,
//! and nothing is worded another way to get past the check.
//!
//! Each of these turns has a key made from the message's, and is journaled before the refusal is
//! settled. So a restart runs it, and running anything here twice starts nothing twice.

use super::*;

/// Where the journal keeps which tools the stopped turns ran.
const DID: &str = "refused_turn_ran";

impl Host {
    /// Journals the turns that follow the refusal of `ctx`'s: one for the message it opened with
    /// and one for each that joined it, so that one the model won't read costs the others nothing.
    /// `None` when nothing follows, and the person gets the host's notice.
    pub(super) fn after_refusal(&self, ctx: &Ctx<'_>, ck: &str) -> Option<Vec<Job>> {
        let job = ctx.job;
        let next = match AfterRefusal::of(&job.key) {
            None => AfterRefusal::Alone,
            Some(AfterRefusal::Alone) => AfterRefusal::Unread,
            Some(AfterRefusal::Unread) => return None,
        };
        let peer = job.params.transport_meta["peer"] == true;
        // After an approval the message's own work has run, and must not run again.
        if ctx.origin.key != job.key || (job.sense_id == "a2a" && !peer) {
            return None;
        }
        let own = Some(job.key.clone());
        let joined: Vec<Job> = (lock(&self.inner.convs).get(ck))
            .into_iter()
            .flat_map(|conv| &conv.turn.absorbed)
            // The rest of the burst it opened with is in its own message already.
            .filter(|joined| !joined.is_handed() && joined.burst != own)
            .cloned()
            .collect();
        let did = self.ran_before(job, &ctx.session_id);
        let mut follows = false;
        let mut jobs = Vec::new();
        for message in std::iter::once(job).chain(&joined) {
            let key = next.key(&message.key);
            let payload = json!({
                "sense_id": message.sense_id,
                "key": key,
                "params": message.params,
                "bound_approval": null,
                "ask": message.ask,
                "came_from": message.came_from,
                DID: did,
            });
            let event = InboundEvent {
                transport: &message.params.transport,
                idempotency_key: &key,
                payload: &payload,
            };
            if let Err(e) = self.inner.store.record_inbound(&event, self.now()) {
                self.alert("after_refusal_unrecorded", &key, &e.to_string());
                continue;
            }
            follows = true;
            // One an earlier attempt journaled may have run by now: then it isn't started again.
            let turn = ReplayTurn {
                inbound_key: key,
                transport: message.params.transport.clone(),
                payload,
                attempts: 0,
                last_started_ms: None,
                last_error: None,
                machine_id: None,
            };
            jobs.extend(self.replay_job(&message.sense_id, turn));
        }
        follows.then_some(jobs)
    }

    /// The tools the turn `job` ran, and the refused one before it. `None` when that can't be known.
    fn ran_before(&self, job: &Job, session: &str) -> Option<Vec<String>> {
        let calls = self.inner.runner.did_beside(session, &job.key)?;
        let earlier = match AfterRefusal::of(&job.key) {
            Some(_) => self.told_ran(&job.key)?,
            None => Vec::new(),
        };
        let names = (calls.iter()).filter_map(|call| call.split_whitespace().next());
        let mut ran: Vec<String> = earlier
            .into_iter()
            .chain(names.map(str::to_string))
            // Neither leaves anything half done: what it sent is told apart.
            .filter(|name| name != "rest" && name != "send_message")
            .collect();
        ran.sort();
        ran.dedup();
        Some(ran)
    }

    /// The tools the turns before `key` ran, as journaled with it.
    fn told_ran(&self, key: &str) -> Option<Vec<String>> {
        let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
        let payload = self.recall_payload(sql, &[key])?;
        serde_json::from_value(payload[DID].clone()).ok()?
    }

    /// Puts `jobs` in front of what waits in the chat `ck`, in order.
    pub(super) fn run_next(&self, ck: &str, jobs: Vec<Job>) {
        for job in jobs.into_iter().rev() {
            if !lock(&self.inner.active_keys).insert(job.key.clone()) {
                continue;
            }
            self.inner.queued.fetch_add(1, Ordering::SeqCst);
            let key = job.key.clone();
            let queued = lock(&self.inner.convs)
                .get_mut(ck)
                .map(|conv| conv.queue.push_front(job));
            if queued.is_none() {
                // Its worker is gone, so the next start runs it.
                self.release(&key);
            }
        }
    }

    /// Runs the turn `turn` for the message `ctx` holds.
    pub(super) fn run_after_refusal(
        &self,
        ctx: &mut Ctx<'_>,
        ck: &str,
        turn: AfterRefusal,
    ) -> bool {
        let job = ctx.job;
        let p = &job.params;
        let ran = self.told_ran(&job.key);
        let sql =
            "SELECT CAST(received_at_ms AS TEXT) FROM inbound_journal WHERE idempotency_key = ?1";
        let came_ms = self.recall_payload(sql, &[ouro_arc::answers(&job.key)]);
        let came_ms = came_ms.and_then(|at| at.as_u64()).unwrap_or(0);
        let sent = self.recent_sends(
            LANDED,
            &p.transport,
            &p.conversation_id,
            came_ms,
            RECENT_SENDS,
        );
        let (brief, pictures) = match turn {
            AfterRefusal::Alone => {
                self.read_files(job);
                let words = self.words_alone(job);
                let pictures = job.read().filter_map(|file| file.picture.as_ref());
                let pictures = pictures.map(|(staged, _)| staged.clone()).collect();
                let group = identity::is_group(&p.transport, &p.transport_meta);
                let brief = alone_brief(&words, &sent, ran.as_deref(), group, self.now());
                (brief, pictures)
            }
            AfterRefusal::Unread => (unread_brief(!sent.is_empty(), ran.as_deref()), Vec::new()),
        };
        self.emit(
            "turn_after_refusal",
            Level::Warn,
            &[
                ("key", json!(job.key)),
                ("alone", json!(turn == AfterRefusal::Alone)),
            ],
        );
        let session = ctx.session_id.clone();
        let finished = self.run_model(ctx, ck, &session, brief, pictures);
        // Its one job was to say so. Silence would leave them waiting for an answer.
        if turn == AfterRefusal::Unread && finished && ctx.sent == 0 && !ctx.wrote {
            return self.deliver(
                ctx,
                OutboundKind::Message,
                None,
                crate::runner::REFUSAL_REPLY,
                None,
            );
        }
        finished
    }

    /// What `job`'s sender wrote, with its heading and the lines about its files.
    fn words_alone(&self, job: &Job) -> String {
        let written = job.params.content_blocks.iter().filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.clone()),
            ContentBlock::Reaction {
                target_external_id,
                name,
            } => Some(format!(
                "[reaction :{name}: to message {target_external_id}]"
            )),
            ContentBlock::ApprovalAnswer { .. } => None,
        });
        let mut lines: Vec<String> = written.collect();
        if let Some(heading) = self.heading(&job.params, false)
            && !(lines.iter()).any(|l| l.contains(heading.strip_suffix(']').unwrap_or(&heading)))
        {
            lines.insert(0, heading);
        }
        lines.splice(0..0, job.waited.clone());
        lines.extend(job.file_notes());
        lines.join("\n")
    }
}

/// What the stopped turns ran, for a turn that must not run it again or say that nothing was done.
fn ran_line(ran: Option<&[String]>) -> Option<String> {
    match ran {
        Some([]) => None,
        Some(ran) => Some(format!(
            "Before it was stopped, that turn ran {}. Something may already be done, so look before you do it again.",
            ran.join(", ")
        )),
        None => Some(
            "What that turn did before it was stopped isn't known, so look before you do something twice."
                .into(),
        ),
    }
}

/// What [`AfterRefusal::Alone`] starts from.
fn alone_brief(
    words: &str,
    sent: &[(u64, String)],
    ran: Option<&[String]>,
    group: bool,
    now_ms: u64,
) -> String {
    let mut brief = String::from(
        "[harness: refused] A safety check at your model's provider stopped your turn on the message below. These checks can misfire, and it may have been something around the message, so here it is by itself, as they wrote it. Left out are this chat's earlier messages, what your other sessions did and your usual overview.\n\nAnswer them in your own voice. If the answer needs what is left out, look it up or say plainly what you can't see right now. Don't guess at it.\n",
    );
    for line in ran_line(ran) {
        brief.push_str(&format!("\n{line}\n"));
    }
    if !sent.is_empty() {
        brief.push_str(
            "\nSince it came in, you sent this chat (newest first); if that already gave them all they asked for, reply NO_REPLY:\n",
        );
        for (at, text) in sent {
            let ago = owed::ago(now_ms, *at);
            brief.push_str(&format!("- {ago}: {}\n", clip(text, RECOVERY_SEND_CHARS)));
        }
    }
    if group {
        brief.push_str("\nThis is a group. If the message isn't for you, reply NO_REPLY.\n");
    }
    brief.push_str(&format!("\nThe message:\n{words}"));
    brief
}

/// What [`AfterRefusal::Unread`] starts from.
fn unread_brief(wrote: bool, ran: Option<&[String]>) -> String {
    let untouched = !wrote && ran == Some(&[]);
    let so_far = if untouched {
        "You haven't read it, nothing has been done about it, and it won't be tried again."
    } else {
        "You were stopped partway: you had already written to them or started on it, and nobody knows how far that got. It won't be tried again."
    };
    let say = if untouched {
        "a safety check on your model stopped you from reading what they just sent, it may well be a false alarm, and nothing has been done about it"
    } else {
        "a safety check on your model stopped you before you had finished with what they just sent, it may well be a false alarm, and you can't tell how much of it is done"
    };
    format!(
        "[harness: refused] The message you are answering is left out, because your model refused every turn that held it. A safety check at the model's provider does that, and it can be a false alarm. {so_far}\n\nTell them so now in your own voice, in one short message: {say}. Don't promise that it will be read later, don't blame them, and don't suggest wording that would get past the check."
    )
}
