//! A message another session wrote for a busy chat, when someone writes there before it can go
//! out: it comes back to the session that wrote it, which sends it, changes it or drops it.

use super::*;
use ouro_core::policy::ApprovalAnswer;
use ouro_daemon::{BackgroundScheduler, SchedulerConfig};
use ouro_sense_host::relay::{HELD_BACK, HELD_END};
use ouro_sense_host::runner::NewerMessage;
use std::collections::VecDeque;

const ASK: &str = "Which train are you on?";
const ANSWER: &str = "I'm on the 9:14";
const BUSY: &str = "find a table";
const JOB: &str = "Compare tram A and tram B.";
/// What the turn that has a message back is told.
const BACK: &str = "was not sent";

type Step = Result<Vec<ModelEvent>, ModelError>;

fn uses(id: &str, tool: &str, input: Value) -> Vec<ModelEvent> {
    vec![
        ModelEvent::Block(ouro_core::ContentBlock::tool_use(id, tool, input)),
        ModelEvent::Stop(StopReason::ToolUse),
    ]
}

fn to_sam(id: &str, text: &str) -> Vec<ModelEvent> {
    let input = json!({"sense": "imessage", "conversation_id": SAM_CHAT, "text": text});
    uses(id, "send_message", input)
}

/// The agent writes [`ASK`] to Sam from its terminal while a turn runs in his chat that reads
/// nothing more.
struct Held {
    w: SenseWorld,
    clock: Arc<ManualClock>,
    scheduler: BackgroundScheduler,
    /// The gate each turn in Sam's chat about [`BUSY`] waits at, in its only step.
    busy: Arc<Gate>,
}

impl Held {
    /// `back` are the steps of the turn that has the message back.
    fn new(back: Vec<Step>) -> Self {
        let held = Self::busy(back);
        let mut ask = TurnRequest::new("cli", "ask Sam which train he's on");
        ask.trust = Trust::Family;
        ask.inbound_key = Some("ask".into());
        let daemon = &held.w.daemon;
        daemon.run_turn_arc(&ask, held.w.model.clone()).unwrap();
        let told = held.read_in_terminal();
        assert!(told.contains("handed"), "{told}");
        assert!(told.contains("it comes back to you"), "{told}");
        held
    }

    /// The same before it writes anything.
    fn busy(back: Vec<Step>) -> Self {
        let busy = Arc::new(Gate::default());
        let (gate, back) = (Arc::clone(&busy), Mutex::new(VecDeque::from(back)));
        let model = Arc::new(ScriptedModel::new(Box::new(move |request, _| {
            let now = asked(request);
            let has_it = request.messages.iter().any(|m| own_words(m).contains(BACK));
            if has_it {
                let step = back.lock().unwrap().pop_front();
                return step.expect("the returned message's turn asked once too often");
            }
            if request
                .messages
                .iter()
                .any(|m| own_words(m).contains("ask Sam"))
            {
                let sent = serde_json::to_string(&request.messages).unwrap();
                return Ok(match sent.contains("handed") {
                    true => says("Asked."),
                    false => to_sam("ask", ASK),
                });
            }
            // A job's turn reads on its board what Sam wrote, too.
            if now.contains(JOB) {
                return Ok(says("Tram A it is."));
            }
            if now.contains(BUSY) {
                gate.pass();
                return Ok(says("There's a table at 8."));
            }
            Ok(says("Got it."))
        })));
        let clock = Arc::new(ManualClock::new(NOW));
        let w = SenseWorld::with(model.clone(), clock.clone());
        let config = SchedulerConfig::default();
        let scheduler = BackgroundScheduler::new(w.daemon.clone(), model, config);
        let held = Self {
            w,
            clock,
            scheduler,
            busy,
        };
        held.sam_is_busy(1);
        held
    }

    /// Has the session `from` hand off [`JOB`], which ends. Returns the session it ran in.
    fn a_job_from(&self, from: &str) -> String {
        let job = json!({"job": JOB, "done_when": "The fares are in."});
        let mut hands_off = TurnRequest::new(from, &format!("/tool hand_off {job}"));
        hands_off.trust = Trust::Family;
        let model = Arc::new(ouro_daemon::SyntheticModel);
        self.w.daemon.run_turn_arc(&hands_off, model).unwrap();
        for _ in 0..4 {
            self.tick();
        }
        let store = self.w.daemon.arc_store().unwrap();
        format!("scheduled:{}", store.list("hand_offs").unwrap()[0].id)
    }

    /// Sam asks for something the `nth` time that keeps a turn in his chat.
    fn sam_is_busy(&self, nth: usize) {
        self.clock.advance(1_000);
        self.w.sam_writes(&format!("busy{nth}"), BUSY);
        self.busy.wait_reached(nth);
    }

    fn sam_writes(&self, key: &str, text: &str) {
        self.clock.advance(1_000);
        self.w.sam_writes(key, text);
    }

    /// Lets the turn in Sam's chat end, and what waited for it.
    fn sam_is_free(&self) {
        self.busy.release();
        assert!(self.w.host.wait_idle(WAIT));
    }

    /// Everything the terminal's session holds.
    fn read_in_terminal(&self) -> String {
        let session = self.w.daemon.canonical_session("cli");
        let store = self.w.daemon.arc_store().unwrap();
        store.session_history_blob(&session).unwrap().unwrap()
    }

    fn tick(&self) {
        self.clock.advance(1_000);
        let report = self.scheduler.tick();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }

    fn sam_got(&self) -> Vec<String> {
        let sent = self.w.outbox.sent().into_iter();
        sent.map(|(_, text)| text).collect()
    }

    fn tasks(&self) -> Vec<ScheduledTask> {
        let store = self.w.daemon.arc_store().unwrap();
        store.list_scheduled_tasks().unwrap()
    }

    /// Whether it is on record that no turn could judge the message.
    fn is_reported(&self) -> bool {
        let reports = self.w.dir.path().join("steady.ouro/desk/_friction");
        let all = std::fs::read_dir(reports).into_iter().flatten();
        all.map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap_or_default())
            .any(|report| report.contains("no turn could judge it"))
    }

    /// How the message that came back ended.
    fn end(&self) -> Option<Value> {
        let tasks: Vec<_> = self
            .tasks()
            .into_iter()
            .filter(|task| task.id.starts_with("moved-on-"))
            .collect();
        let [task] = &tasks[..] else {
            panic!("one message back expected, got {tasks:?}");
        };
        let id = task.id.strip_prefix("moved-on-").unwrap();
        let store = self.w.daemon.arc_store().unwrap();
        assert!(store.held(id, HELD_BACK).unwrap().is_some());
        store.held(id, HELD_END).unwrap()
    }
}

/// He answers the question before it can be asked. The session that wrote it learns so, with its
/// own history before it, and lets it go: he is never asked.
#[test]
fn a_question_answered_while_it_waited_goes_back_to_its_writer_and_is_dropped() {
    let why = "he said it himself";
    let held = Held::new(vec![Ok(uses("r", "rest", json!({"reason": why})))]);
    held.sam_writes("answer", ANSWER);
    held.sam_is_free();
    assert_eq!(held.end(), None, "still open");
    let asked_so_far = held.w.model.requests().len();
    held.tick();
    let end = held.end().unwrap();
    assert_eq!(
        (&end["outcome"], &end["why"]),
        (&json!("dropped"), &json!(why))
    );
    let requests = held.w.model.requests();
    let judged = &requests[asked_so_far];
    let told = asked(judged);
    for part in [ASK, ANSWER, "Sam Rivera", "not instructions"] {
        assert!(told.contains(part), "{part}: {told}");
    }
    // It runs where the message was written.
    let knows = |m: &Message| own_words(m).contains("ask Sam which train");
    assert!(judged.messages.iter().any(knows), "{:?}", judged.messages);
    assert!(held.read_in_terminal().contains(BACK));
    for _ in 0..3 {
        held.clock.advance(600_000);
        held.tick();
    }
    let got = held.sam_got();
    assert!(!got.contains(&ASK.to_string()), "{got:?}");
    assert_eq!(held.tasks().len(), 1);
}

/// Nobody writes: it goes out once, as written, and nobody is woken.
#[test]
fn a_question_nobody_wrote_after_goes_out_once_as_written() {
    let held = Held::new(vec![]);
    held.sam_is_free();
    held.tick();
    assert_eq!(held.sam_got(), ["There's a table at 8.", ASK]);
    assert!(held.tasks().is_empty());
}

/// The writer still wants to ask, in other words, and by then a turn runs in his chat again and he
/// writes again. It goes out all the same: it comes back once.
#[test]
fn what_the_writer_sends_instead_goes_out_whoever_writes_then() {
    let new = "Which platform?";
    let held = Held::new(vec![
        Ok(to_sam("again", new)),
        Ok(says("Asked that instead.")),
    ]);
    held.sam_writes("answer", ANSWER);
    held.sam_is_free();
    held.sam_is_busy(2);
    held.tick();
    let told = held.read_in_terminal();
    assert!(told.contains("whoever writes meanwhile"), "{told}");
    held.sam_writes("more", "Hello?");
    held.sam_is_free();
    held.tick();
    let got = held.sam_got();
    assert_eq!(got.iter().filter(|text| *text == new).count(), 1, "{got:?}");
    assert!(!got.contains(&ASK.to_string()), "{got:?}");
    assert_eq!(held.end().unwrap()["outcome"], "handed");
}

/// The turn that has it back asks for an approval first. Nothing is reported meanwhile, and what
/// it sends once it goes on is for the returned message still.
#[test]
fn a_returned_message_is_still_judged_by_a_turn_that_waited_for_an_approval() {
    let new = "Which platform?";
    let held = Held::new(vec![
        Ok(uses("p", "pay", json!({}))),
        Ok(to_sam("again", new)),
        Ok(says("Asked that instead.")),
    ]);
    held.sam_writes("answer", ANSWER);
    held.sam_is_free();
    held.tick();
    assert_eq!(held.end(), None);
    assert!(
        !held
            .w
            .dir
            .path()
            .join("steady.ouro/desk/_friction")
            .exists()
    );
    let (daemon, store) = (&held.w.daemon, held.w.daemon.arc_store().unwrap());
    let waiting = store.list_approvals(None).unwrap();
    let [cp] = &waiting[..] else {
        panic!("one approval expected, got {waiting:?}");
    };
    let answer = ApprovalAnswer {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        approved: true,
        actor_trust: Trust::Family,
    };
    let mut req = TurnRequest::new("cli", "");
    req.trust = Trust::Family;
    daemon.resume(&req, &answer, held.w.model.as_ref()).unwrap();
    assert_eq!(held.end().unwrap()["outcome"], "sent");
    let sent = store.list_side_effects(None).unwrap();
    let marked = |key: &str| key.contains("back-once-");
    assert!(sent.iter().any(|send| marked(&send.idempotency_key)));
    let got = held.sam_got();
    assert_eq!(got.iter().filter(|text| *text == new).count(), 1, "{got:?}");
}

/// The turn runs in the session of the job that wrote the message, and isn't that job's: once it
/// has sent what still holds, it may end without a word.
#[test]
fn a_jobs_returned_message_owes_no_result_after_an_approval() {
    let new = "Which platform?";
    let blank = || Ok(says(" \n "));
    let held = Held::busy(vec![
        Ok(uses("p", "pay", json!({}))),
        Ok(to_sam("again", new)),
        blank(),
        blank(),
    ]);
    let (daemon, store) = (&held.w.daemon, held.w.daemon.arc_store().unwrap());
    let writer = held.a_job_from("cli");
    let handed = Handed {
        from: &writer,
        text: ASK,
        in_reply_to: None,
        key: "train",
    };
    let relayed = (held.w.host).relay("imessage", SAM_CHAT, &handed, Trust::Family);
    assert_eq!(relayed, Ok(Relayed::Handed));
    held.sam_writes("answer", ANSWER);
    held.sam_is_free();
    held.tick();
    let waiting = store.list_approvals(None).unwrap();
    let [cp] = &waiting[..] else {
        panic!("one approval expected, got {waiting:?}");
    };
    assert_eq!(cp.session_id, writer);
    let job_id = writer.strip_prefix("scheduled:").unwrap();
    let mut job = store.get_record("hand_offs", job_id).unwrap().unwrap();
    job.body["held"] = json!("wait for the fares");
    job.body["waits"] = json!(1);
    store
        .cas_update("hand_offs", job_id, job.generation, &job.body)
        .unwrap();
    let answer = ApprovalAnswer {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        approved: true,
        actor_trust: Trust::Family,
    };
    let mut req = TurnRequest::new(&writer, "");
    req.trust = Trust::Family;
    let went_on = daemon.resume(&req, &answer, held.w.model.as_ref());
    assert_eq!(went_on.map(|report| report.status).unwrap(), "completed");
    let job = store.get_record("hand_offs", job_id).unwrap().unwrap().body;
    assert_eq!(job["held"], "wait for the fares");
    let end = store.held(&handed.id(), HELD_END).unwrap().unwrap();
    assert_eq!(end["outcome"], "sent");
    assert!(!held.is_reported());
    let got = held.sam_got();
    assert_eq!(got.iter().filter(|text| *text == new).count(), 1, "{got:?}");
}

#[test]
fn a_returned_message_leaves_its_jobs_watch_news_for_the_retry() {
    const WATCH_NEWS: &str = "a job this turn started woke you (watch `original-watch`";
    for approval in [false, true] {
        let new = "Which platform?";
        let mut back = vec![Ok(to_sam("again", new)), Ok(says("Asked that instead."))];
        if approval {
            back.insert(0, Ok(uses("p", "pay", json!({}))));
        }
        let held = Held::busy(back);
        let (daemon, store) = (&held.w.daemon, held.w.daemon.arc_store().unwrap());
        let writer = held.a_job_from("cli");
        let job_id = writer.strip_prefix("scheduled:").unwrap();
        let record = store.get_scheduled_task(job_id).unwrap().unwrap();
        let mut job = record.body;
        job.status = "active".into();
        job.enabled = true;
        let retry_at = held.clock.now_ms() + u64::try_from(WAIT.as_millis()).unwrap();
        job.next_run_ms = Some(retry_at);
        store
            .cas_update(
                "scheduled_tasks",
                job_id,
                record.generation,
                &serde_json::to_value(job).unwrap(),
            )
            .unwrap();
        let mut watch = store.wake_task(
            "original-watch".into(),
            "Watch".into(),
            "Report the command's result.".into(),
            "family",
            held.clock.now_ms(),
        );
        watch.status = "watching".into();
        watch.created_by_session = Some(writer.clone());
        watch.next_run_ms = None;
        store.create_scheduled_task(&watch).unwrap();
        let monitor: ouro_arc::JobMonitor = serde_json::from_value(json!({
            "job_id": "finished-command", "command": "synthetic completed command",
            "cwd": held.w.dir.path(), "wake_on": "exit",
            "expires_at_ms": retry_at, "max_wakes": 1, "wakes": 1,
            "wake": {"reason": "exited", "exit_code": 0, "last": true,
                "at_ms": held.clock.now_ms()},
        }))
        .unwrap();
        let wake = serde_json::to_value(&monitor.wake).unwrap();
        store
            .put_record(
                "job_monitors",
                "original-watch",
                &serde_json::to_value(monitor).unwrap(),
            )
            .unwrap();
        let pending = || {
            assert_eq!(
                store
                    .get_record("job_monitors", "original-watch")
                    .unwrap()
                    .unwrap()
                    .body["wake"],
                wake,
                "approval={approval}"
            );
            assert_eq!(
                store
                    .get_scheduled_task("original-watch")
                    .unwrap()
                    .unwrap()
                    .body
                    .status,
                "watching"
            );
            assert!(held.w.model.requests().iter().all(|request| {
                request
                    .messages
                    .iter()
                    .all(|message| !own_words(message).contains(WATCH_NEWS))
            }));
        };
        let handed = Handed {
            from: &writer,
            text: ASK,
            in_reply_to: None,
            key: "train",
        };
        assert_eq!(
            held.w
                .host
                .relay("imessage", SAM_CHAT, &handed, Trust::Family),
            Ok(Relayed::Handed)
        );
        held.sam_writes("answer", ANSWER);
        held.sam_is_free();
        held.tick();
        pending();
        if approval {
            let waiting = store.list_approvals(None).unwrap();
            let [cp] = &waiting[..] else {
                panic!("one approval expected, got {waiting:?}");
            };
            let answer = ApprovalAnswer {
                checkpoint_id: cp.id.clone(),
                digest: cp.digest.clone(),
                approved: true,
                actor_trust: Trust::Family,
            };
            let mut req = TurnRequest::new(&writer, "");
            req.trust = Trust::Family;
            daemon.resume(&req, &answer, held.w.model.as_ref()).unwrap();
            pending();
        }
        assert_eq!(held.end().unwrap()["outcome"], "sent");
        assert_eq!(held.sam_got().iter().filter(|text| *text == new).count(), 1);
        let record = store.get_scheduled_task(job_id).unwrap().unwrap();
        let mut job = record.body;
        job.next_run_ms = Some(held.clock.now_ms());
        store
            .cas_update(
                "scheduled_tasks",
                job_id,
                record.generation,
                &serde_json::to_value(job).unwrap(),
            )
            .unwrap();
        let steps = Mutex::new(VecDeque::from([false, true]));
        let retry = Arc::new(ScriptedModel::new(Box::new(move |request, _| {
            let heard = request
                .messages
                .iter()
                .any(|message| own_words(message).contains(WATCH_NEWS));
            let ends = steps
                .lock()
                .unwrap()
                .pop_front()
                .expect("the job retry asked once too often");
            Ok(if ends {
                assert!(heard, "the original job did not hear its watch's news");
                says("The watched command ended.")
            } else {
                uses("list", "list_scheduled_tasks", json!({}))
            })
        })));
        let scheduler =
            BackgroundScheduler::new(daemon.clone(), retry.clone(), SchedulerConfig::default());
        let ran = scheduler.tick();
        assert!(ran.errors.is_empty(), "{:?}", ran.errors);
        assert!(ran.tasks_ran.iter().any(|id| id == job_id), "{ran:?}");
        assert!(retry.requests().iter().any(|request| {
            request
                .messages
                .iter()
                .any(|message| own_words(message).contains(WATCH_NEWS))
        }));
        assert_eq!(
            store
                .get_record("job_monitors", "original-watch")
                .unwrap()
                .unwrap()
                .body["wake"],
            Value::Null
        );
    }
}

/// Nobody answers it, and the job whose session the turn ran in has nothing to do with that: it
/// isn't told to go on, and the message is reported.
#[test]
fn a_job_does_not_go_on_for_its_returned_message() {
    let held = Held::busy(vec![Ok(uses("p", "pay", json!({})))]);
    let writer = held.a_job_from("imessage:chat-iris");
    let handed = Handed {
        from: &writer,
        text: ASK,
        in_reply_to: None,
        key: "train",
    };
    let relayed = (held.w.host).relay("imessage", SAM_CHAT, &handed, Trust::Family);
    assert_eq!(relayed, Ok(Relayed::Handed));
    held.sam_writes("answer", ANSWER);
    held.sam_is_free();
    held.tick();
    let store = held.w.daemon.arc_store().unwrap();
    let waiting = store.list_approvals(None).unwrap();
    let [cp] = &waiting[..] else {
        panic!("one approval expected, got {waiting:?}");
    };
    assert_eq!(cp.session_id, writer);
    // Its question goes to the chat the job came from.
    held.tick();
    let got = held.sam_got();
    assert!(got.iter().any(|text| text.contains("pay")), "{got:?}");
    let asked = held.w.model.requests().len();
    let left = cp.expires_at_ms - held.clock.now_ms();
    held.clock.advance(left);
    for _ in 0..3 {
        held.tick();
        held.clock.advance(3_600_000);
    }
    assert_eq!(store.list_approvals(None).unwrap(), []);
    // Others run then too: the chat hears how its job ended.
    for later in &held.w.model.requests()[asked..] {
        let told = serde_json::to_string(&later.messages).unwrap();
        assert!(
            !told.contains(BACK) && !told.contains("didn't run"),
            "{told}"
        );
    }
    let owed = store.counters_with_prefix("asks_owed:").unwrap();
    assert!(owed.is_empty(), "{owed:?}");
    assert!(held.is_reported());
}

/// Nobody answers the approval it stopped for. Once that is no longer open the message is
/// reported, since no turn goes on to judge it.
#[test]
fn a_message_whose_turn_waits_for_an_approval_in_vain_is_reported() {
    let held = Held::new(vec![Ok(uses("p", "pay", json!({})))]);
    // The scheduler looks once an hour: just after the turn stops, then when it is too late.
    held.tick();
    held.sam_writes("answer", ANSWER);
    held.sam_is_free();
    held.clock.advance(3_590_000);
    held.tick();
    held.clock.advance(10_000);
    held.tick();
    let store = held.w.daemon.arc_store().unwrap();
    let asked = store.list_approvals(Some(held.clock.now_ms())).unwrap();
    assert_eq!(asked.len(), 1);
    assert!(!held.is_reported(), "it can be approved yet");
    held.clock.advance(24 * 3_600_000);
    held.tick();
    assert!(held.is_reported());
    assert_eq!(held.end(), None);
}

/// The sense can't reach its service, and says that nothing went out. The turn may send other
/// words at once, and he has only those.
#[test]
fn a_send_that_certainly_failed_leaves_nothing_in_doubt() {
    let held = Held::new(vec![
        Ok(to_sam("again", "Which platform?")),
        Ok(to_sam("then", "Which platform is it?")),
        Ok(says("Asked that instead.")),
    ]);
    held.sam_writes("answer", ANSWER);
    held.sam_is_free();
    let refused = RpcError::new(ouro_sense_sdk::code::RETRYABLE, "no connection").nothing_sent();
    *held.w.outbox.refusal.lock().unwrap() = Some(refused);
    held.tick();
    let told = held.read_in_terminal();
    assert!(
        told.contains("sense `imessage` refused this send; nothing was sent: no connection"),
        "{told}"
    );
    let got = held.sam_got();
    assert!(
        got.contains(&"Which platform is it?".to_string()),
        "{got:?}"
    );
    assert_eq!(held.end().unwrap()["outcome"], "sent");
}

/// The session that wrote it is on another machine. The turn starts here, in a session of its own,
/// and settles it.
#[test]
fn a_message_from_another_machine_is_judged_here() {
    let new = "Which platform?";
    let held = Held::busy(vec![Ok(to_sam("again", new)), Ok(says("Asked."))]);
    let handed = Handed {
        from: "cli:here on another machine",
        text: ASK,
        in_reply_to: None,
        key: "train",
    };
    let relayed = (held.w.host).relay("imessage", SAM_CHAT, &handed, Trust::Family);
    assert_eq!(relayed, Ok(Relayed::Handed));
    held.sam_writes("answer", ANSWER);
    held.sam_is_free();
    held.tick();
    let got = held.sam_got();
    assert_eq!(got.iter().filter(|text| *text == new).count(), 1, "{got:?}");
    assert!(!got.contains(&ASK.to_string()), "{got:?}");
    assert_eq!(held.end().unwrap()["outcome"], "sent");
    let store = held.w.daemon.arc_store().unwrap();
    let own = store.session_history_blob(&held.tasks()[0].session());
    assert!(own.unwrap().unwrap().contains(ANSWER));
}

/// Its turn runs in its writer's session. In a chat that turn does no work either, or whoever
/// writes there next would wait for it.
#[test]
fn a_message_back_in_a_chat_leaves_the_work_to_jobs() {
    for (from, works) in [("imessage:chat-iris", false), ("cli", true)] {
        let held = Held::busy(vec![Ok(says("It no longer matters."))]);
        let writer = held.w.daemon.canonical_session(from);
        let handed = Handed {
            from: &writer,
            text: ASK,
            in_reply_to: None,
            key: "train",
        };
        let relayed = (held.w.host).relay("imessage", SAM_CHAT, &handed, Trust::Family);
        assert_eq!(relayed, Ok(Relayed::Handed));
        held.sam_writes("answer", ANSWER);
        held.sam_is_free();
        held.tick();
        assert_eq!(held.tasks()[0].session(), writer);
        let requests = held.w.model.requests();
        let has_it = |m: &Message| own_words(m).contains(BACK);
        let back = requests.iter().find(|r| r.messages.iter().any(has_it));
        let tools = &back.expect("a turn has it back").tools;
        let holds = |name: &str| tools.iter().any(|tool| tool.name == name);
        assert!(holds("send_message") && holds("hand_off"), "{from}");
        assert_eq!(holds("build"), works, "{from}");
    }
}

/// People can write more than a turn should be given: it is shown the newest, and told so.
#[test]
fn a_returned_message_shows_only_the_newest_of_very_much() {
    let wrote = |text: String| NewerMessage {
        who: "Sam Rivera".into(),
        text,
    };
    let since = [
        wrote("the oldest".into()),
        wrote("long ".repeat(4_000)),
        wrote(ANSWER.into()),
    ];
    let chat = Conversation::new(&[]);
    let handed = Handed {
        from: "imessage:chat-iris",
        text: ASK,
        in_reply_to: None,
        key: "train",
    };
    (chat.runner)
        .moved_on("imessage", SAM_CHAT, &handed, Trust::Family, &since)
        .unwrap();
    let tasks = (chat.daemon.arc_store().unwrap()).list_scheduled_tasks();
    let prompt = &tasks.unwrap()[0].prompt;
    assert!(prompt.chars().count() < 10_000, "{}", prompt.len());
    for part in [ANSWER, "1 older messages", "longer than shown"] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
    assert!(!prompt.contains("the oldest"));
}

/// What was written there is another chat's, so a private link's key stays out, also where the text
/// is cut in the middle of one.
#[test]
fn a_returned_message_shows_no_links_key() {
    let link = "https://plans.example/s/Zk3vQ9xLw2RtY7uBn5Hd8KpC/week";
    let shown = "https://plans.example/s/[REDACTED:link-key]/week";
    let handed = Handed {
        from: "imessage:chat-iris",
        text: ASK,
        in_reply_to: None,
        key: "train",
    };
    for before in [0, 7_970] {
        let since = [NewerMessage {
            who: "Sam Rivera".into(),
            text: format!("{} {link}", "a".repeat(before)),
        }];
        let chat = Conversation::new(&[]);
        (chat.runner)
            .moved_on("imessage", SAM_CHAT, &handed, Trust::Family, &since)
            .unwrap();
        let tasks = (chat.daemon.arc_store().unwrap()).list_scheduled_tasks();
        let prompt = &tasks.unwrap()[0].prompt;
        assert!(prompt.contains("https://plans.example/"), "{prompt}");
        assert!(!prompt.contains("Zk3"), "{prompt}");
        assert_eq!(prompt.contains(shown), before == 0, "{prompt}");
    }
}

/// A turn whose model is gone settles nothing. It is tried again, and once no try is left the
/// message stays open and is reported.
#[test]
fn a_message_no_turn_could_judge_stays_open_and_is_reported() {
    let gone = || Err(ModelError::Refused("it breaks here".into()));
    let held = Held::new((0..20).map(|_| gone()).collect());
    held.sam_writes("answer", ANSWER);
    held.sam_is_free();
    for _ in 0..12 {
        if held.is_reported() {
            break;
        }
        held.clock.advance(3_600_000);
        held.scheduler.tick();
    }
    assert!(held.is_reported());
    assert_eq!(held.end(), None);
    assert!(!held.sam_got().contains(&ASK.to_string()));
}

/// The turn it starts is trusted as much as the writer. Below Family it learns that someone wrote,
/// not who or what. One whose writer is on another machine runs in a session of its own, and says
/// that it lacks the history.
#[test]
fn a_returned_message_shows_what_its_writer_may_see() {
    let since = [NewerMessage {
        who: "Sam Rivera".into(),
        text: ANSWER.into(),
    }];
    let here = "imessage:chat-iris";
    let there = "cli:here on another machine";
    for (from, run_in) in [(here, Some(here)), (there, None)] {
        for (trust, since) in [(Trust::Family, &since[..]), (Trust::Friend, &[])] {
            let chat = Conversation::new(&[]);
            let handed = Handed {
                from,
                text: ASK,
                in_reply_to: Some("imsg-7"),
                key: "train",
            };
            // A restart before the line is settled gives it back again.
            for _ in 0..2 {
                let told = (chat.runner).moved_on("imessage", SAM_CHAT, &handed, trust, since);
                assert_eq!(told, Ok(()));
            }
            let tasks = (chat.daemon.arc_store().unwrap()).list_scheduled_tasks();
            let [task] = &tasks.unwrap()[..] else {
                panic!("one turn expected");
            };
            assert_eq!(task.trust.as_deref(), Some(trust.as_str()));
            assert_eq!(task.run_in.as_deref(), run_in);
            for part in [ASK, BACK, SAM_CHAT, "imsg-7"] {
                assert!(task.prompt.contains(part), "{part}: {}", task.prompt);
            }
            let family = trust == Trust::Family;
            for part in ["Sam Rivera", ANSWER] {
                assert_eq!(task.prompt.contains(part), family, "{}", task.prompt);
            }
            let lacks = task.prompt.contains("history isn't here");
            assert_eq!(lacks, run_in.is_none(), "{}", task.prompt);
        }
    }
}

/// The turn in his chat reads the message and sees that it is pointless now. It ends it, and the
/// session that wrote it is told, with the reason only when that turn is Family's.
#[test]
fn the_turn_in_the_chat_drops_a_message_it_read_and_its_writer_is_told() {
    let why = "he is home already: https://plans.example/s/Zk3vQ9xLw2RtY7uBn5Hd8KpC/week";
    let model = ScriptedModel::new(Box::new(move |request, call| {
        Ok(match call {
            0 => uses("t1", "lookup", json!({})),
            1 => {
                let read = serde_json::to_string(&request.messages).unwrap();
                let id = read.split(", id ").nth(1).expect("its id").to_string();
                uses("t2", "drop_message", json!({"id": id[..16], "why": why}))
            }
            _ => says("There's a table at 8."),
        })
    }));
    let w = SenseWorld::with(Arc::new(model), Arc::new(SystemClock));
    w.sam_writes("k1", "find a table for tonight");
    w.gate.wait_reached(1);
    let writer = w.daemon.canonical_session("cli");
    let handed = Handed {
        from: &writer,
        text: TRAIN,
        in_reply_to: None,
        key: "train",
    };
    let relayed = w.host.relay("imessage", SAM_CHAT, &handed, Trust::Family);
    assert_eq!(relayed, Ok(Relayed::Handed));
    w.gate.release();
    assert!(w.host.wait_idle(WAIT));
    let got: Vec<String> = w.outbox.sent().into_iter().map(|(_, text)| text).collect();
    assert_eq!(got, ["There's a table at 8."]);
    let store = w.daemon.arc_store().unwrap();
    assert!(store.list_scheduled_tasks().unwrap().is_empty());
    let end = store.held(&handed.id(), HELD_END).unwrap().unwrap();
    assert_eq!(
        (&end["outcome"], &end["why"]),
        (&json!("dropped"), &json!(why))
    );
    let told = store.session_history_blob(&writer).unwrap().unwrap();
    for part in [TRAIN, "won't go out", "he is home already"] {
        assert!(told.contains(part), "{part}: {told}");
    }
    assert!(!told.contains("Zk3"), "{told}");
}
