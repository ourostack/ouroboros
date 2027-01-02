//! What a scheduled turn knows of the run it takes over, held unchanged until that turn ends.

use super::*;
use crate::TurnRequest;
use ouro_core::CancelToken;

pub(super) struct Active {
    key: String,
    peers: Vec<Started>,
    token: Option<CancelToken>,
    notice: Option<String>,
    /// A guest's turn, which isn't told about the owner's machines.
    guest: bool,
}

struct Started {
    key: String,
    machine: String,
    name: String,
    started_ms: Option<u64>,
    heard_ms: u64,
    note_ms: u64,
    /// Where its run stood still while its copy was up. Hearing that copy is then no news until
    /// the run gets on.
    hung_at: Option<(u64, u64)>,
    told: bool,
}

impl Started {
    /// When it began, or was due where its build didn't say.
    fn began(&self) -> Option<u64> {
        let due = || self.key.rsplit_once(':')?.1.parse().ok();
        self.started_ms.or_else(due)
    }

    fn called(&self, guest: bool) -> String {
        if guest {
            "Another copy of you".into()
        } else {
            format!(
                "Copy {} (machine {})",
                quoted(&self.name),
                quoted(&self.machine)
            )
        }
    }
}

pub(crate) struct TakingOver<'a> {
    copies: &'a Copies,
    session: String,
}

impl Drop for TakingOver<'_> {
    fn drop(&mut self) {
        lock(&self.copies.state).takeovers.remove(&self.session);
    }
}

fn quoted(text: &str) -> String {
    json!(ouro_mind::prompt::neutralize_turn_context_tags(text)).to_string()
}

/// When the last of `chat`'s finished runs in `turns` began.
fn last_done<'a>(turns: impl IntoIterator<Item = &'a RecentTurn>, chat: &str) -> Option<u64> {
    turns
        .into_iter()
        .filter(|t| t.state == "done" && t.chat == chat)
        .filter_map(|t| t.started_ms)
        .max()
}

impl State {
    /// Whether the turn in `session` has the work of a run on `machine` that hasn't got on since.
    pub(super) fn took_over(&self, session: &str, machine: &str) -> bool {
        let here = self
            .takeovers
            .iter()
            .filter(|(at, _)| same_session(at, session));
        here.flat_map(|(_, active)| &active.peers)
            .any(|run| run.machine == machine && !run.told)
    }
}

impl Copies {
    pub(super) fn remember_takeover(state: &mut State, key: &str, session: &str, now: u64) {
        if !crate::heart::scheduler::is_occurrence(key) {
            return;
        }
        if state.takeovers.get(session).is_some_and(|a| a.key == key) {
            return;
        }
        let peers = state
            .peers
            .values()
            .filter_map(|peer| {
                let run = peer.note.turns.iter().find(|t| {
                    t.state == "running"
                        && (t.key == key || session.starts_with("habit:") && t.chat == session)
                })?;
                let hung = peer.trails.get(&run.key).filter(|t| {
                    peer.alive(now) && now.saturating_sub(t.grew_ms.max(t.until_ms)) >= SILENT
                });
                Some(Started {
                    hung_at: hung.map(|t| (t.at, t.call)),
                    key: run.key.clone(),
                    machine: peer.note.machine.clone(),
                    name: peer.note.name.clone(),
                    started_ms: run.started_ms,
                    heard_ms: peer.moved_ms,
                    note_ms: peer.note.at_ms,
                    told: false,
                })
            })
            .collect::<Vec<_>>();
        if !peers.is_empty() {
            state.takeovers.insert(
                session.into(),
                Active {
                    key: key.into(),
                    peers,
                    token: None,
                    notice: None,
                    guest: false,
                },
            );
        }
    }

    pub(super) fn forget_ended_takeover(state: &mut State, key: &str) {
        state
            .takeovers
            .retain(|_, active| active.notice.is_some() || active.key != key);
    }

    pub(super) fn forget_unstarted_takeovers(state: &mut State, pending: &[String]) {
        let State {
            takeovers, acting, ..
        } = state;
        takeovers.retain(|session, active| {
            active.notice.is_some()
                || pending.contains(&active.key)
                || acting.values().any(|(chat, _)| chat == session)
        });
    }

    pub(crate) fn taking_over<'a>(&'a self, req: &mut TurnRequest) -> Option<TakingOver<'a>> {
        let key = req
            .inbound_key
            .as_deref()
            .filter(|k| crate::heart::scheduler::is_occurrence(k))?;
        let now = self.clock.now_ms();
        let (mut active, done_there) = {
            let mut state = lock(&self.state);
            if !state.takeovers.contains_key(&req.session) {
                Self::remember_takeover(&mut state, key, &req.session, now);
            }
            let active = state.takeovers.remove(&req.session)?;
            let notes = state.peers.values().flat_map(|p| &p.note.turns);
            (active, last_done(notes, &req.session))
        };
        // A habit's earlier run that a later one has since made good is no longer taken over.
        if let Some(since) = active
            .peers
            .iter()
            .filter(|p| p.key != key)
            .filter_map(Started::began)
            .min()
        {
            let here = self
                .store
                .recent_turns(since, u32::MAX)
                .unwrap_or_else(|error| {
                    self.context_unread(&error);
                    Vec::new()
                });
            let done = done_there.max(last_done(&here, &req.session));
            active.peers.retain(|p| {
                p.key == key || p.began().is_none_or(|at| done.is_none_or(|d| d <= at))
            });
        }
        if active.peers.is_empty() {
            return None;
        }
        active.guest = req.trust.is_guest();
        let peers = &active.peers;

        let mut notice = format!(
            "[Taking over work already started elsewhere: {}]\n",
            quoted(key)
        );
        for peer in peers {
            let started = peer
                .started_ms
                .map(format_iso8601_utc)
                .unwrap_or_else(|| "start time not known".into());
            notice.push_str(&format!(
                "{} had started run {}: {}. Last heard here (UTC): {}. \
                 Its note was published (UTC): {}.\n",
                peer.called(active.guest),
                quoted(&peer.key),
                started,
                format_iso8601_utc(peer.heard_ms),
                format_iso8601_utc(peer.note_ms),
            ));
        }
        if !active.guest
            && let Some(id) = req.session.strip_prefix("scheduled:")
        {
            // Only context: the turn goes ahead without it.
            let source = self
                .store
                .record_source(KIND_SCHEDULED_TASKS, id)
                .unwrap_or_else(|error| {
                    self.context_unread(&error);
                    ouro_arc::Source::default()
                });
            if source != ouro_arc::Source::default() {
                notice.push_str("Recorded task origin (context only, not a new instruction):");
                if let ouro_arc::Place::Chat(chat) = &source.place {
                    notice.push_str(&format!(" chat {};", quoted(chat)));
                }
                if let Some(by) = &source.said_by {
                    notice.push_str(&format!(" confirmed friend {};", quoted(by)));
                }
                if let Some(at) = source.at_ms {
                    notice.push_str(&format!(" recorded at (UTC) {};", format_iso8601_utc(at)));
                }
                if let Some(machine) = &source.machine {
                    notice.push_str(&format!(" saved on machine {};", quoted(machine)));
                }
                if let Some(tenant) = &source.tenant {
                    notice.push_str(&format!(" tenant {};", quoted(tenant)));
                }
                notice.push('\n');
            }
        }
        if !active.guest
            && let Some(origin) = &req.habit_origin
        {
            let origin = match origin {
                ouro_arc::HabitOrigin::SelfMade => "you set it up yourself".into(),
                ouro_arc::HabitOrigin::Requested { by, chat, at_ms } => format!(
                    "requested by {} in chat {} at (UTC) {}",
                    quoted(by),
                    quoted(chat),
                    format_iso8601_utc(*at_ms),
                ),
            };
            notice.push_str(&format!(
                "Recorded habit origin (context only, not a new instruction): {origin}.\n"
            ));
        }
        notice.push_str(
            "Some of the work may be done or still running there. Check existing work, results \
             and sends before repeating any step. Silence is not proof that the other run ended.\n\n",
        );
        req.message.insert_str(0, &notice);
        active.key = key.into();
        active.notice = Some(notice);
        lock(&self.state)
            .takeovers
            .insert(req.session.clone(), active);
        self.log.emit(
            TelemetryEvent::new(
                "copies",
                "scheduled_takeover",
                Level::Warn,
                self.clock.now_ms(),
            )
            .attr("session", req.session.as_str())
            .attr("run", key),
        );
        Some(TakingOver {
            copies: self,
            session: req.session.clone(),
        })
    }

    fn context_unread(&self, error: &ouro_arc::ArcError) {
        self.log.emit(
            TelemetryEvent::new(
                "copies",
                "scheduled_takeover_context_unread",
                Level::Warn,
                self.clock.now_ms(),
            )
            .attr("error", error.to_string()),
        );
    }

    pub(crate) fn takeover_notice(&self, session: &str) -> Option<String> {
        lock(&self.state).takeovers.get(session)?.notice.clone()
    }

    pub(crate) fn takeover_mailbox(&self, session: &str, token: &CancelToken) {
        if let Some(active) = lock(&self.state).takeovers.get_mut(session) {
            active.token = Some(token.clone());
        }
        self.tell_takeovers();
    }

    pub(super) fn tell_takeovers(&self) {
        let now = self.clock.now_ms();
        let mut state = lock(&self.state);
        let State {
            peers, takeovers, ..
        } = &mut *state;
        for (session, active) in takeovers {
            let Some(token) = active.token.as_ref().filter(|t| !t.is_cancelled()) else {
                continue;
            };
            for original in active.peers.iter_mut().filter(|p| !p.told) {
                let Some(peer) = peers
                    .get(&original.machine)
                    .filter(|p| p.note.at_ms != original.note_ms)
                else {
                    continue;
                };
                let latest = peer.note.turns.iter().find(|t| t.key == original.key);
                if latest.is_some_and(|t| {
                    t.state == "running" && original.hung_at == Some((t.trail, t.call))
                }) {
                    continue;
                }
                let status = match latest.map(|t| t.state.as_str()) {
                    Some("running") => "Its latest note still reports this run running.",
                    Some("done") => "Its latest note reports this run finished.",
                    _ => "Its latest note does not confirm whether this run ended.",
                };
                let guidance = format!(
                    "{} was heard again (UTC): {}. {status} You took over its run {}. \
                     Check existing work and leave the work to that copy if it is still on it; \
                     do not repeat completed steps.",
                    original.called(active.guest),
                    format_iso8601_utc(peer.moved_ms),
                    quoted(&original.key),
                );
                let id = format!("takeover-return:{}:{}", active.key, original.machine);
                let added = token.steer_warning(&guidance, &id);
                original.told = true;
                self.log.emit(
                    TelemetryEvent::new("copies", "takeover_peer_returned", Level::Info, now)
                        .attr("session", session.as_str())
                        .attr("machine", original.machine.as_str())
                        .attr("queued", added),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::{ManualClock, telemetry::NullSink};

    const NOW: u64 = 1_800_000_000_000;

    fn copy(dir: &Path, name: &str, clock: &Arc<ManualClock>) -> Copies {
        let bundle = dir.join(name);
        let store = ArcStore::open_bundle(&bundle).unwrap();
        Copies::new(
            Place {
                bundle,
                remote: String::new(),
                machine: name.into(),
                name: name.into(),
                host: String::new(),
                vault: None,
            },
            store,
            clock.clone(),
            Box::new(Here::default),
            Arc::new(NullSink),
        )
    }

    fn run(key: &str, chat: &str, state: &str, began: u64) -> RecentTurn {
        RecentTurn {
            key: key.into(),
            chat: chat.into(),
            started_ms: Some(began),
            state: state.into(),
            trail: 1,
            call: 0,
            limit_ms: 0,
            went_out: None,
        }
    }

    /// Another copy's note of `turn`, as `here` hears it now.
    fn hears(here: &Copies, first: &Copies, turn: RecentTurn) {
        let now = here.clock.now_ms();
        let mut note = first.note(now, false).unwrap();
        note.turns = vec![turn];
        let mut state = lock(&here.state);
        let peer = Peer::new(note, now, state.peers.get("first"));
        state.peers.insert("first".into(), peer);
    }

    /// Both machines wrote "on it" and were refused: were each to take the other's word for the
    /// answer, neither would tell the person.
    #[test]
    fn a_copy_that_was_refused_after_a_word_of_its_own_has_answered_once_it_told_of_that() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(NOW));
        let (here, first) = (
            copy(dir.path(), "second", &clock),
            copy(dir.path(), "first", &clock),
        );
        let (chat, key) = ("teams:a:chat", "teams:teams:one");
        hears(&here, &first, run(key, chat, "done", NOW));
        assert_eq!(here.still_to_tell(key, false), Say::Done, "it answered");
        let cases = [
            ("queued", None, Say::Act),
            ("running", None, Say::Act),
            ("open", None, Say::Act),
            ("done", Some(false), Say::Act),
            ("done", Some(true), Say::Done),
            ("done", None, Say::Done),
        ];
        for (state, went_out, says) in cases {
            hears(&here, &first, run(key, chat, "done", NOW));
            let mut tells = run("teams:teams:one#refused", chat, state, NOW);
            tells.went_out = went_out;
            (lock(&here.state).peers.get_mut("first").unwrap().note.turns).push(tells);
            let now = here.still_to_tell(key, false);
            assert_eq!(now, says, "{state} {went_out:?}");
            // A machine that only comes back to the question leaves it, as after any answer.
            assert_eq!(here.still_mine(key, false), Say::Done);
        }
    }

    fn request(session: &str, key: &str) -> TurnRequest {
        let mut req = TurnRequest::new(session, "Check results");
        req.inbound_key = Some(key.into());
        req
    }

    #[test]
    fn a_hung_run_is_not_handed_back_until_it_gets_on() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(NOW));
        let (here, first) = (
            copy(dir.path(), "second", &clock),
            copy(dir.path(), "first", &clock),
        );
        let (chat, key) = ("scheduled:bins", format!("scheduled:bins:{NOW}"));
        let mut turn = run(&key, chat, "running", NOW);
        hears(&here, &first, turn.clone());
        clock.advance(SILENT);
        hears(&here, &first, turn.clone());
        let mut req = request(chat, &key);
        let _guard = here.taking_over(&mut req).unwrap();
        let token = CancelToken::new();
        here.takeover_mailbox(chat, &token);
        let machine = first.place.machine.clone();
        let has = |session: &str| lock(&here.state).took_over(session, &machine);
        assert!(has(chat) && has("scheduled:bins/sub-1-a"));
        assert!(!has("scheduled:other"));
        clock.advance(MINUTE);
        hears(&here, &first, turn.clone());
        here.tell_takeovers();
        assert_eq!(token.steering_len(), 0, "it only beats on");
        clock.advance(MINUTE);
        turn.trail += 1;
        hears(&here, &first, turn);
        here.tell_takeovers();
        assert_eq!(token.steering_len(), 1, "its run got on");
    }

    #[test]
    fn a_send_by_a_run_taken_over_is_not_left_to_the_copy_it_stood_still_on() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(NOW));
        let (here, first) = (
            copy(dir.path(), "second", &clock),
            copy(dir.path(), "first", &clock),
        );
        let (chat, key) = ("scheduled:bins", format!("scheduled:bins:{NOW}"));
        let beats = |trail: u64| {
            let mut turn = run(&key, chat, "running", NOW);
            turn.trail = trail;
            hears(&here, &first, turn);
            let send = json!({"key": "k", "sense": "teams", "to": "guest-01", "from": chat,
                "state": "trying", "at_ms": NOW});
            let send = serde_json::from_value(send).unwrap();
            let mut state = lock(&here.state);
            state.peers.get_mut("first").unwrap().note.sends = Some(vec![send]);
        };
        beats(1);
        clock.advance(SILENT);
        beats(1);
        let told = |from: &str, guest: bool| {
            here.sent_elsewhere(from, guest, "teams", "guest-01", "Bins out")
                .unwrap()
                .instead("Bins out", None, guest)
        };
        assert!(told(chat, false).contains("leave it to that copy"));
        let mut req = request(chat, &key);
        let _guard = here.taking_over(&mut req).unwrap();
        let shown = here.sends_from(&[chat]).unwrap();
        for words in [&shown, &told(chat, false)] {
            assert!(words.contains("stood still"), "{words}");
            assert!(!words.contains("leave it to that copy"), "{words}");
        }
        assert!(told("imessage:other", false).contains("leave it to that copy"));
        let friend = told(chat, true);
        assert!(friend.contains("another copy of you"), "{friend}");
        assert!(!friend.contains("on first"), "{friend}");
        // It got on, so the work is that copy's again.
        let token = CancelToken::new();
        here.takeover_mailbox(chat, &token);
        clock.advance(MINUTE);
        beats(2);
        here.tell_takeovers();
        assert!(told(chat, false).contains("leave it to that copy"));
    }

    #[test]
    fn a_habit_run_made_good_since_is_no_longer_taken_over() {
        for by_other in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let clock = Arc::new(ManualClock::new(NOW));
            let (here, first) = (
                copy(dir.path(), "second", &clock),
                copy(dir.path(), "first", &clock),
            );
            let chat = "habit:pulse";
            hears(
                &here,
                &first,
                run(&format!("habit:pulse:{NOW}"), chat, "running", NOW),
            );
            clock.advance(5 * MINUTE);
            let at = clock.now_ms();
            let made_good = format!("habit:pulse:{at}");
            let taken = here.taking_over(&mut request(chat, &made_good));
            assert!(taken.is_some(), "nobody has made it good yet");
            drop(taken);
            if by_other {
                let mut note = first.note(at, false).unwrap();
                note.machine = "third".into();
                note.turns = vec![run(&made_good, chat, "done", at)];
                let third = Peer::new(note, at, None);
                lock(&here.state).peers.insert("third".into(), third);
            } else {
                let payload = json!({"session": chat, "message": "Check results"});
                here.store
                    .record_inbound(
                        &ouro_arc::InboundEvent {
                            transport: "scheduler",
                            idempotency_key: &made_good,
                            payload: &payload,
                        },
                        at,
                    )
                    .unwrap();
                here.store.begin_turn(&made_good, 5, at).unwrap();
                here.store.complete_turn(&made_good).unwrap();
            }
            clock.advance(60 * MINUTE);
            let mut later = request(chat, &format!("habit:pulse:{}", clock.now_ms()));
            assert!(here.taking_over(&mut later).is_none(), "{by_other}");
            assert_eq!(later.message, "Check results");
        }
    }

    #[test]
    fn a_guests_turn_is_told_of_the_other_run_but_not_of_the_machine() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(NOW));
        let (here, first) = (
            copy(dir.path(), "second", &clock),
            copy(dir.path(), "first", &clock),
        );
        let (chat, key) = ("scheduled:bins", format!("scheduled:bins:{NOW}"));
        hears(&here, &first, run(&key, chat, "running", NOW));
        let mut req = request(chat, &key);
        req.trust = ouro_core::Trust::Acquaintance;
        let _guard = here.taking_over(&mut req).unwrap();
        clock.advance(SILENT);
        hears(&here, &first, run(&key, chat, "running", NOW));
        let token = CancelToken::new();
        here.takeover_mailbox(chat, &token);
        let told = token.take_steering().join("\n");
        for words in [&req.message, &told] {
            assert!(words.contains("Another copy of you"), "{words}");
            assert!(!words.contains("\"first\""), "{words}");
        }
    }

    #[test]
    fn old_start_times_stay_unknown_and_returns_are_urgent_once_only_while_active() {
        let dir = tempfile::tempdir().unwrap();
        let now = NOW;
        let clock = Arc::new(ManualClock::new(now));
        let copy = |name: &str| copy(dir.path(), name, &clock);
        let (here, first) = (copy("second"), copy("first"));
        let key = format!("scheduled:example:{now}");
        let mut note = first.note(now, false).unwrap();
        note.turns.push(RecentTurn {
            key: key.clone(),
            chat: "scheduled:example".into(),
            started_ms: None,
            state: "running".into(),
            trail: 0,
            call: 0,
            limit_ms: 0,
            went_out: None,
        });
        lock(&here.state)
            .peers
            .insert("first".into(), Peer::new(note.clone(), now, None));
        let mut unstarted = TurnRequest::new("scheduled:example", "A different occurrence");
        unstarted.inbound_key = Some(format!("scheduled:example:{}", now + 1));
        assert!(here.taking_over(&mut unstarted).is_none());
        assert_eq!(unstarted.message, "A different occurrence");
        let mut manual = TurnRequest::new("cli", "Not scheduled");
        assert!(here.taking_over(&mut manual).is_none());

        let task = serde_json::from_value(json!({
            "id": "example", "title": "Synthetic wake", "prompt": "Check results",
            "schedule": format_iso8601_utc(now), "next_run_ms": now,
            "enabled": true, "one_shot": true, "status": "active"
        }))
        .unwrap();
        here.store.create_scheduled_task(&task).unwrap();
        here.store
            .put_record(
                ouro_arc::KIND_JOB_MONITORS,
                "example",
                &json!({
                    "job_id": "synthetic-ended-job", "command": "synthetic", "cwd": ".",
                    "wake_on": "exit", "expires_at_ms": now, "max_wakes": 1, "wakes": 1,
                    "done": true, "wake": {"reason": "exited", "last": true, "at_ms": now}
                }),
            )
            .unwrap();
        for (alone, status) in [false, true]
            .into_iter()
            .flat_map(|alone| ["running", "done", "absent"].map(|status| (alone, status)))
        {
            if alone {
                clock.advance(GONE);
                let mut state = lock(&here.state);
                state.read_ms = clock.now_ms();
                state.settle_until = 0;
            }
            lock(&here.state)
                .peers
                .insert("first".into(), Peer::new(note.clone(), now, None));
            assert!(here.tasks_to_leave(&[]).unwrap().is_empty());
            let claim = here
                .store
                .claim_due_scheduled_task(clock.now_ms(), "held", false, &[])
                .unwrap()
                .unwrap();
            assert!(here.tasks_to_leave(&[]).unwrap().is_empty());
            here.ended("scheduled:unrelated:0");
            let mut returned = note.clone();
            returned.at_ms = now + 1;
            if status == "absent" {
                returned.turns.clear();
            } else {
                returned.turns[0].state = status.into();
            }
            // This return precedes prompt preparation, after the scheduler admitted the run.
            lock(&here.state)
                .peers
                .insert("first".into(), Peer::new(returned, now + 1, None));
            assert!(here.tasks_to_leave(&[]).unwrap().is_empty());
            let mut req = TurnRequest::new("scheduled:example", "Check results");
            req.inbound_key = Some(key.clone());
            let guard = here.taking_over(&mut req).unwrap();
            assert!(req.message.starts_with("[Taking over work already started"));
            assert!(req.message.contains("start time not known"));
            assert!(!req.message.contains("Recorded task origin"));
            let opening = req.message.clone();
            // A return between request preparation and mailbox opening must not disappear.
            here.tell_takeovers();
            let token = CancelToken::new();
            here.takeover_mailbox(&req.session, &token);
            assert!(token.has_steering());
            assert_eq!(token.steering_len(), 1);
            let guidance = token.take_steering().join("\n");
            let expected = match status {
                "running" => "still reports this run running",
                "done" => "reports this run finished",
                _ => "does not confirm whether this run ended",
            };
            assert!(guidance.contains(expected), "{guidance}");
            assert_eq!(req.message, opening);
            here.tell_takeovers();
            assert_eq!(token.steering_len(), 0);
            token.cancel();
            drop(guard);
            assert!(lock(&here.state).takeovers.is_empty());
            here.tell_takeovers();
            assert_eq!(token.steering_len(), 0);
            here.store.release_scheduled_task_claim(&claim).unwrap();
        }
    }
}
