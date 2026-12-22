#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! The same agent on two machines at once, each with its own bundle folder and store, sharing
//! only the bundle's git remote. Whatever starts, stops or sleeps, each piece of work is done
//! once.

use ouro_arc::{ArcStore, ScheduledTask};
use ouro_core::{
    CancelToken, Clock, ManualClock, ModelError, ModelExecutor, ModelRequest, ModelStream,
};
use ouro_daemon::heart::copies::{Copies, Here, Place, report};
use ouro_daemon::{
    BackgroundScheduler, Daemon, SchedulerConfig, SyntheticModel, build_sense_host,
    ensure_sense_token,
};
use ouro_mind::LaneName;
use ouro_sense_host::host::{Copies as _, Host};
use ouro_sense_sdk::telemetry::NullSink;
use ouro_sense_sdk::transport::{Connection, Connector, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, ContentBlock, DeliveryReceipt, InboundParams, OutboundParams,
    RpcError, SenseClient, SenseHandler,
};
use serde_json::json;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SECOND: u64 = 1_000;
const MINUTE: u64 = 60 * SECOND;
const T0: u64 = 1_800_000_000_000;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// Answers every turn, and remembers what each was asked.
struct Model {
    asked: Mutex<Vec<String>>,
    /// The next call on any copy hangs while this is set, and takes it.
    hang: Arc<Mutex<Option<Arc<AtomicBool>>>>,
}

impl ModelExecutor for Model {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let asked = request.messages.last().map(|m| m.text());
        self.asked.lock().unwrap().push(asked.unwrap_or_default());
        let hang = self.hang.lock().unwrap().take();
        while hang.as_ref().is_some_and(|h| h.load(SeqCst)) {
            std::thread::sleep(Duration::from_millis(10));
        }
        SyntheticModel.complete(request, cancel)
    }
}

struct Phone {
    sent: Arc<Mutex<Vec<String>>>,
    chat: Chat,
    clock: Arc<ManualClock>,
}

/// When each message from the agent landed in the chat, whichever machine sent it.
type Chat = Arc<Mutex<Vec<u64>>>;

impl SenseHandler for Phone {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.sent.lock().unwrap().push(p.text);
        self.chat.lock().unwrap().push(self.clock.now_ms());
        Ok(DeliveryReceipt {
            external_message_id: "sent".into(),
            delivered_at: 1,
        })
    }
    fn answered(&self, _: &str, after_ms: u64) -> Result<bool, RpcError> {
        Ok(self.chat.lock().unwrap().iter().any(|at| *at > after_ms))
    }
}

struct Wire(Host);

impl Connector for Wire {
    fn connect(&self) -> std::io::Result<Connection> {
        let (client, host_end) = duplex();
        let host = self.0.clone();
        std::thread::spawn(move || host.serve_connection(host_end));
        Ok(client)
    }
}

struct World {
    dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    chat: Chat,
    hang: Arc<Mutex<Option<Arc<AtomicBool>>>>,
}

struct Copy {
    machine: &'static str,
    copies: Arc<Copies>,
    scheduler: BackgroundScheduler,
    model: Arc<Model>,
    store: ArcStore,
    host: Host,
    sense: SenseClient,
    sent: Arc<Mutex<Vec<String>>>,
}

impl World {
    /// Two machines' bundles of one agent, with an hourly habit that has never run.
    fn new() -> Self {
        let world = Self {
            dir: tempfile::tempdir().unwrap(),
            clock: Arc::new(ManualClock::new(T0)),
            chat: Arc::default(),
            hang: Arc::default(),
        };
        std::fs::create_dir(world.dir.path().join("remote.git")).unwrap();
        git(
            &world.dir.path().join("remote.git"),
            &["init", "-q", "--bare"],
        );
        for machine in ["mini", "studio"] {
            world.bundle(machine);
        }
        world
    }

    fn root(&self, machine: &str) -> std::path::PathBuf {
        self.dir.path().join(machine).join("twin.ouro")
    }

    fn bundle(&self, machine: &str) {
        let root = self.root(machine);
        std::fs::create_dir_all(root.join("habits")).unwrap();
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        let agent = json!({
            "name": "twin",
            "outward": {"provider": "synthetic", "model": "synthetic-outward"},
            "inner": {"provider": "synthetic", "model": "synthetic-inner"},
            "senses": {"imessage": {"enabled": true}},
            "sync": {"enabled": true},
        });
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Kind.").unwrap();
        std::fs::write(
            root.join("habits/pulse.md"),
            "---\ntitle: Pulse\ninterval: 1h\nstatus: active\n---\nTake the pulse.\n",
        )
        .unwrap();
        let remote = self.dir.path().join("remote.git");
        // As a second copy is set up: with the first one's key.
        std::fs::create_dir(root.join("state")).unwrap();
        std::fs::write(
            root.join("state/copies.key"),
            format!("{}=", "A".repeat(43)),
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(
            &root,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
    }

    fn start(&self, machine: &'static str) -> Copy {
        let root = self.root(machine);
        let clock: Arc<dyn Clock> = self.clock.clone();
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        let model = Arc::new(Model {
            asked: Mutex::default(),
            hang: Arc::clone(&self.hang),
        });
        let executor: Arc<dyn ModelExecutor> = model.clone();
        let host =
            build_sense_host(daemon.clone(), executor.clone(), LaneName::Outward, vec![]).unwrap();
        let seen = host.clone();
        let place = Place {
            bundle: root.clone(),
            remote: "origin".into(),
            machine: machine.into(),
            name: machine.into(),
        };
        let store = daemon.arc_store().unwrap();
        let copies = Arc::new(Copies::new(
            place,
            store.clone(),
            clock,
            Box::new(move || {
                let on = seen.is_connected("imessage");
                let mut here = Here::of(&seen);
                here.senses = on.then(|| "imessage".to_string()).into_iter().collect();
                here
            }),
        ));
        daemon.set_copies(copies.clone());
        host.set_copies(copies.clone());
        let sent = Arc::default();
        let (_, token) = ensure_sense_token(&root, "imessage").unwrap();
        let sense = SenseClient::start(
            ClientConfig::new("imessage", &token, Capabilities::default()),
            Arc::new(Wire(host.clone())),
            Arc::new(Phone {
                sent: Arc::clone(&sent),
                chat: Arc::clone(&self.chat),
                clock: self.clock.clone(),
            }),
            Arc::new(NullSink),
        );
        assert!(sense.wait_connected(Duration::from_secs(30)));
        Copy {
            machine,
            copies,
            scheduler: BackgroundScheduler::new(daemon, executor, SchedulerConfig::default()),
            model,
            store,
            host,
            sense,
            sent,
        }
    }

    /// Lets time pass for the copies that are up, each on a thread of its own as on its own
    /// machine.
    fn pass(&self, ms: u64, up: &[&Copy]) {
        // Long waits go a minute at a time: every step runs git for each copy.
        let step = if ms > 6 * MINUTE { MINUTE } else { 15 * SECOND };
        for _ in 0..ms.div_ceil(step) {
            self.clock.advance(step);
            std::thread::scope(|s| {
                for copy in up {
                    s.spawn(|| {
                        copy.copies.beat();
                        let report = copy.scheduler.tick();
                        assert!(report.errors.is_empty(), "{:?}", report.errors);
                        if step == MINUTE {
                            // A daemon says at once what it began; the next step is too late.
                            copy.copies.beat();
                        }
                    });
                }
            });
        }
    }

    /// Has the next model call, on whichever copy, hang until the answer is set to `false`.
    fn hang_next(&self) -> Arc<AtomicBool> {
        let hangs = Arc::new(AtomicBool::new(true));
        *self.hang.lock().unwrap() = Some(Arc::clone(&hangs));
        hangs
    }

    /// Like [`Self::pass`], slowly enough for the hosts' own threads to keep up.
    fn pass_for_chats_while_busy(&self, ms: u64, up: &[&Copy]) {
        for _ in 0..ms.div_ceil(30 * SECOND) {
            self.pass(30 * SECOND, up);
            std::thread::sleep(Duration::from_millis(2_200));
        }
    }

    /// The same, then until no copy is working on a chat.
    fn pass_for_chats(&self, ms: u64, up: &[&Copy]) {
        self.pass_for_chats_while_busy(ms, up);
        for copy in up {
            assert!(copy.host.wait_idle(Duration::from_secs(30)));
        }
    }

    fn message(&self, id: &str) -> InboundParams {
        InboundParams {
            idempotency_key: format!("bb:msg:{id}"),
            transport: "imessage".into(),
            conversation_id: "iMessage;-;+15550199".into(),
            thread_id: None,
            sender_external_id: "+15550199".into(),
            sent_at: self.clock.now_ms(),
            content_blocks: vec![ContentBlock::Text {
                text: format!("question {id}"),
            }],
            attachments: vec![],
            transport_meta: json!({}),
        }
    }
}

impl Copy {
    fn asked(&self, what: &str) -> usize {
        let asked = self.model.asked.lock().unwrap();
        asked.iter().filter(|a| a.contains(what)).count()
    }

    /// A reminder made on this copy.
    fn remind(&self, id: &str, at_ms: u64) {
        let task: ScheduledTask = serde_json::from_value(json!({
            "id": id, "title": id, "prompt": format!("remember {id}"),
            "schedule": ouro_arc::format_iso8601_utc(at_ms), "next_run_ms": at_ms,
            "last_run_ms": null, "enabled": true, "one_shot": true, "status": "active",
        }))
        .unwrap();
        self.store.create_scheduled_task(&task).unwrap();
    }

    fn hear(&self, message: InboundParams) {
        assert!(self.sense.send_inbound(&message).unwrap().accepted);
    }

    fn sent(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
}

fn total(copies: &[&Copy], what: &str) -> usize {
    copies.iter().map(|c| c.asked(what)).sum()
}

#[test]
fn copies_started_together_run_each_habit_and_task_once() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    a.remind("bins", T0 + 3 * MINUTE);
    b.remind("post", T0 + 3 * MINUTE);
    w.pass(6 * MINUTE, &[&a, &b]);
    for once in ["Take the pulse", "remember bins", "remember post"] {
        assert_eq!(total(&[&a, &b], once), 1, "{once}");
    }
    w.pass(74 * MINUTE, &[&a, &b]);
    assert_eq!(total(&[&a, &b], "Take the pulse"), 2);
}

#[test]
fn a_copy_that_dies_loses_nothing_and_repeats_nothing_when_it_returns() {
    for (dies, stays) in [("mini", "studio"), ("studio", "mini")] {
        let w = World::new();
        let (gone, left) = (w.start(dies), w.start(stays));
        gone.remind("bins", T0 + 20 * MINUTE);
        w.pass(5 * MINUTE, &[&gone, &left]);
        assert_eq!(total(&[&gone, &left], "Take the pulse"), 1);
        drop(gone);
        w.pass(80 * MINUTE, &[&left]);
        assert_eq!(left.asked("remember bins"), 1, "{dies} died");
        assert!(left.asked("Take the pulse") >= 1, "{dies} died");

        let pulses = left.asked("Take the pulse");
        let back = w.start(dies);
        w.pass(10 * MINUTE, &[&back, &left]);
        assert_eq!(total(&[&back, &left], "remember bins"), 1);
        assert_eq!(total(&[&back, &left], "Take the pulse"), pulses);
        let task = back.store.get_scheduled_task("bins").unwrap().unwrap();
        assert_eq!(task.body.status, "completed");
    }
}

#[test]
fn copies_that_slept_and_wake_together_run_what_fell_due_once() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(5 * MINUTE, &[&a, &b]);
    w.clock.advance(8 * 60 * MINUTE);
    w.pass(6 * MINUTE, &[&a, &b]);
    assert_eq!(total(&[&a, &b], "Take the pulse"), 2);
}

#[test]
fn a_message_both_copies_hear_is_answered_once_whichever_is_up() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(3 * MINUTE, &[&a, &b]);
    for c in [&a, &b] {
        c.hear(w.message("one"));
        c.hear(w.message("two"));
    }
    w.pass_for_chats(3 * MINUTE, &[&a, &b]);
    for asked in ["question one", "question two"] {
        assert_eq!(total(&[&a, &b], asked), 1, "{asked}");
    }
    // The second may join the first one's turn, which then answers both.
    assert!((1..=2).contains(&(a.sent() + b.sent())));
    // Each hears alone what the other, being down, never does.
    for (up, id) in [(&a, "three"), (&b, "four")] {
        up.hear(w.message(id));
        w.pass_for_chats(6 * MINUTE, &[up]);
        assert_eq!(up.asked(&format!("question {id}")), 1, "{}", up.machine);
    }
    // A copy that hears it late, back from sleep, finds it answered.
    let sent = b.sent();
    b.hear(w.message("three"));
    w.pass_for_chats(4 * MINUTE, &[&b, &a]);
    assert_eq!((b.asked("question three"), b.sent()), (0, sent));
}

#[test]
fn a_run_whose_trail_stands_still_is_taken_over_though_its_copy_beats_on() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(5 * MINUTE, &[&a, &b]);
    a.remind("bins", w.clock.now_ms() + 2 * MINUTE);
    w.pass(MINUTE, &[&a, &b]);
    let hangs = w.hang_next();
    let ticking = [AtomicBool::new(false), AtomicBool::new(false)];
    std::thread::scope(|s| {
        let mut began = None;
        for _ in 0..60 {
            w.clock.advance(15 * SECOND);
            for (copy, busy) in [&a, &b].into_iter().zip(&ticking) {
                copy.copies.beat();
                if !busy.swap(true, SeqCst) {
                    s.spawn(move || {
                        copy.scheduler.tick();
                        busy.store(false, SeqCst);
                    });
                }
            }
            std::thread::sleep(Duration::from_millis(500));
            let runs = total(&[&a, &b], "remember bins");
            if runs == 1 {
                began.get_or_insert(w.clock.now_ms());
            } else if runs == 2 {
                break;
            }
        }
        hangs.store(false, SeqCst);
        let took = w.clock.now_ms() - began.expect("the first run");
        assert!((3 * MINUTE..=4 * MINUTE).contains(&took), "{took}");
    });
    assert_eq!((a.asked("remember bins"), b.asked("remember bins")), (1, 1));
}

#[test]
fn a_slow_answer_whose_trail_grows_is_worked_on_and_sent_once() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(3 * MINUTE, &[&a, &b]);
    let hangs = w.hang_next();
    for c in [&a, &b] {
        c.hear(w.message("one"));
    }
    // A minute and a half, twice what the next copy waits.
    for _ in 0..6 {
        w.pass(15 * SECOND, &[&a, &b]);
        std::thread::sleep(Duration::from_millis(2_200));
    }
    assert_eq!(total(&[&a, &b], "question one"), 1);
    assert_eq!(a.sent() + b.sent(), 0);
    hangs.store(false, SeqCst);
    w.pass_for_chats(3 * MINUTE, &[&a, &b]);
    assert_eq!(total(&[&a, &b], "question one"), 1);
    assert_eq!(a.sent() + b.sent(), 1);
}

#[test]
fn an_answer_that_hangs_is_given_by_the_other_copy_and_sent_once() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(3 * MINUTE, &[&a, &b]);
    let hangs = w.hang_next();
    for c in [&a, &b] {
        c.hear(w.message("one"));
    }
    for _ in 0..12 {
        w.pass(30 * SECOND, &[&a, &b]);
        std::thread::sleep(Duration::from_millis(2_200));
    }
    assert_eq!((a.asked("question one"), b.asked("question one")), (1, 1));
    assert_eq!(a.sent() + b.sent(), 1);
    hangs.store(false, SeqCst);
    w.pass_for_chats(MINUTE, &[&a, &b]);
    assert_eq!(a.sent() + b.sent(), 1);
}

#[test]
fn a_good_morning_sent_meanwhile_does_not_swallow_the_answer() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(3 * MINUTE, &[&a, &b]);
    let hangs = w.hang_next();
    for c in [&a, &b] {
        c.hear(w.message("one"));
    }
    std::thread::sleep(Duration::from_millis(500));
    // A habit on one of the copies writes to the same chat.
    w.chat.lock().unwrap().push(w.clock.now_ms() + 1);
    w.pass_for_chats_while_busy(MINUTE, &[&a, &b]);
    hangs.store(false, SeqCst);
    w.pass_for_chats(4 * MINUTE, &[&a, &b]);
    assert_eq!(total(&[&a, &b], "question one"), 1);
    assert_eq!(a.sent() + b.sent(), 1);
}

#[test]
fn a_task_cancelled_on_one_copy_runs_on_none() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    a.remind("bins", T0 + 8 * MINUTE);
    w.pass(5 * MINUTE, &[&a, &b]);
    b.store.cancel_scheduled_task("bins").unwrap();
    w.pass(8 * MINUTE, &[&a, &b]);
    assert_eq!(total(&[&a, &b], "remember bins"), 0);
}

#[test]
fn a_copy_on_its_own_answers_at_once_and_knows_the_others_by_their_notes() {
    let w = World::new();
    let a = w.start("mini");
    w.pass(3 * MINUTE, &[&a]);
    assert!(a.copies.alone());
    a.hear(w.message("one"));
    assert!(a.host.wait_idle(Duration::from_secs(30)));
    assert_eq!((a.asked("question one"), a.sent()), (1, 1));

    // Without its remote it still answers.
    std::fs::rename(w.dir.path().join("remote.git"), w.dir.path().join("away")).unwrap();
    w.pass(5 * MINUTE, &[&a]);
    a.hear(w.message("two"));
    w.pass_for_chats(MINUTE, &[&a]);
    assert_eq!(a.asked("question two"), 1);
}

#[test]
fn a_note_on_the_remote_shows_no_chat_or_prompt_and_a_wrong_key_shows_in_doctor() {
    let w = World::new();
    std::fs::remove_file(w.root("studio").join("state/copies.key")).unwrap();
    // A remote may refuse commits from any other address than the bundle's own.
    git(&w.root("mini"), &["config", "user.email", "twin@work"]);
    git(&w.root("studio"), &["config", "user.email", "twin@work"]);
    let (a, b) = (w.start("mini"), w.start("studio"));
    a.remind("bins", T0 + 60 * MINUTE);
    a.hear(w.message("one"));
    w.pass(2 * MINUTE, &[&a, &b]);
    let out = Command::new("git")
        .arg("-C")
        .arg(w.dir.path().join("remote.git"))
        .args(["log", "--all", "--format=%ae %ce%n%B"])
        .output()
        .unwrap();
    let said = String::from_utf8(out.stdout).unwrap();
    assert!(said.len() > 100);
    assert!(said.contains("twin@work twin@work") && !said.contains("localhost"));
    for private in ["15550199", "bins", "imessage", "mini"] {
        assert!(!said.contains(private), "{private}");
    }
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
    let seen = report(&w.root("mini"), now).unwrap();
    let seen = seen.as_array().unwrap();
    assert!(
        seen.iter()
            .any(|c| c["machine"] == "studio" && c["unreadable"] == true)
    );
}

#[test]
fn doctor_hears_of_the_copies_and_a_clean_stop() {
    let w = World::new();
    assert!(report(&w.root("mini"), T0).is_none());
    let (a, b) = (w.start("mini"), w.start("studio"));
    // Real beats this time, for the last note.
    let (beat_a, beat_b) = (a.copies.start(), b.copies.start());
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while a.copies.alone() || report(&w.root("mini"), T0).is_none() {
        assert!(std::time::Instant::now() < until);
        a.copies.beat();
    }
    drop(beat_b);
    a.copies.beat();
    drop(beat_a);
    let said = report(&w.root("mini"), w.clock.now_ms()).unwrap();
    let studio = said.as_array().unwrap().iter();
    let studio = studio.clone().find(|c| c["name"] == "studio").unwrap();
    assert_eq!(
        (&studio["stopped"], &studio["alive"]),
        (&json!(true), &json!(false))
    );
    assert_eq!(studio["senses"], json!(["imessage"]));
}

#[test]
fn a_run_cut_off_here_and_finished_by_another_copy_is_not_gone_on_with() {
    let w = World::new();
    let b = w.start("studio");
    w.pass(5 * MINUTE, &[&b]);
    let since = w.clock.now_ms() - 10 * MINUTE;
    let runs = b.store.recent_turns(since, 9).unwrap();
    let ran = runs.iter().find(|t| t.chat == "habit:pulse").unwrap();

    // The other machine died in the middle of that run.
    let a = w.start("mini");
    let payload = json!({"session": "habit:pulse", "message": "Take the pulse."});
    let event = ouro_arc::InboundEvent {
        transport: "scheduler",
        idempotency_key: &ran.key,
        payload: &payload,
    };
    a.store.record_inbound(&event, T0).unwrap();
    a.store.begin_turn(&ran.key, 5, T0).unwrap();
    a.store.recover_incomplete(5).unwrap();
    let cut_off = || a.store.cut_off_turn("habit:pulse").unwrap();
    assert_eq!(cut_off().as_ref(), Some(&ran.key));

    w.pass(MINUTE, &[&a, &b]);
    assert_eq!(cut_off(), None);
}
