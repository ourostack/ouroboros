//! Host lost mid-run (#2997): the agent's two copies, each with its own bundle, store, scheduler
//! and model, sharing only the bundle's git remote, the way two machines do. They beat and tick
//! every 30 s as a daemon does, on one simulated clock, through the real `Copies`, scheduler,
//! turn loop, tools and git. Nothing here stands in for the takeover; it happens or it doesn't.
//!
//! The seed picks which copy is first in line for the habit, whether both run on one machine,
//! when the second starts, and one of two runs:
//!
//! - **Lost**: the first copy's machine goes down while its model call is in flight. The other
//!   must finish the run within the bound the engine README gives, with one effect in the world,
//!   and never start it before 3 minutes of silence. Once the lost copy's note is older than
//!   doctor's window, doctor must say the agent has one copy left. The lost copy then comes back
//!   and must not run it again.
//! - **Slow**: the first copy takes longer than 3 minutes but keeps going, a tool call every
//!   minute or two, each writing a note of its progress. The other must never take it over.
//!
//! Each write the habit asks for names a file of its own, so every run of the tool in the world
//! leaves one: a repeat can't hide by writing over the first. Two controls prove the checks bite:
//! a takeover that finishes past the bound fails, and two copies that can't read each other's
//! notes, so both run the habit, fail for the repeat.
//!
//! This is a test of `ouro-sim`, not one of its library scenarios: it drives `ouro-daemon`, which
//! the simulator's library may not depend on (`tools/check-dag.py`).

use ouro_arc::ArcStore;
use ouro_core::{
    CancelToken, Clock, ContentBlock, ManualClock, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, StopReason,
};
use ouro_daemon::heart::copies::{
    COPIES_NOT_READY, COPIES_ONE_MACHINE, COPIES_TOO_FEW, Copies, Health, Here, Place, health,
    report_at,
};
use ouro_daemon::{
    BackgroundScheduler, DEFAULT_SCHEDULER_TICK, Daemon, SchedulerConfig, SyntheticModel,
};
use ouro_sense_host::host::Copies as _;
use ouro_sim::prng::SimRng;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const SECOND: u64 = 1_000;
const MINUTE: u64 = 60 * SECOND;
const T0: u64 = 1_800_000_000_000;
/// How far the clock moves at a time.
const STEP: u64 = 5 * SECOND;
/// How often a copy with company publishes its note and reads the others', and one on its own
/// looks for company: `heart::copies`' `BEAT` and `LONE_LOOK`.
const BEAT: u64 = 30 * SECOND;
const LONE_LOOK: u64 = MINUTE;
/// How long a run may stand still before another copy goes ahead: `heart::copies`' `SILENT`.
const SILENT: u64 = 3 * MINUTE;
/// How long doctor counts another copy alive after its last note: `SILENT` and 2 minutes.
const DOCTOR_WINDOW: u64 = 5 * MINUTE;
/// The engine README's bound: a run a lost copy was in is finished within 4 minutes of that
/// copy's last note (3 minutes of silence, a beat to read it and a tick to act), plus however
/// long the run itself takes, which is nothing here.
const BOUND: u64 = 4 * MINUTE;
const PROMPT: &str = "Take the pulse";
/// The start of each effect file's name; the rest is the count of writes asked for so far.
const EFFECT: &str = "pulse-effect-";

fn git(dir: &Path, args: &[&str]) -> Result<(), String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    out.status
        .success()
        .then_some(())
        .ok_or_else(|| format!("git {args:?}: {out:?}"))
}

/// What the first copy to take the habit up does with it.
#[derive(Clone, Copy)]
enum First {
    /// Its machine goes down with the model call in flight.
    Lost,
    /// It makes `steps` tool calls, each writing a note of its progress, `every` ms apart, before
    /// it does the work.
    Slow { steps: u32, every: u64 },
    /// It does the work at once, as the other does.
    Plain,
}

/// A run made to fail, to show the checks would catch it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Control {
    None,
    /// The copy that takes over is slow to finish, past the bound.
    LateFinish,
    /// The copies have different keys, so neither reads the other and both run the habit.
    Blind,
}

struct Shared {
    first: First,
    /// The copy that took the habit up first.
    leader: Mutex<Option<&'static str>>,
    /// Lets a call that waits end at once: the run is over.
    release: AtomicBool,
    /// Writes asked for so far, in the whole world.
    effects: AtomicU32,
    /// Until when the copy that takes over holds back its write (0: it doesn't).
    late_until: AtomicU64,
}

/// One copy's model. The habit asks it to write the effect file, then to answer.
struct Model {
    label: &'static str,
    clock: Arc<ManualClock>,
    shared: Arc<Shared>,
    /// When each habit turn began here.
    turns: Mutex<Vec<u64>>,
    /// Calls in the turn under way.
    step: AtomicU32,
    leads: AtomicBool,
    /// The time a call here waits for; `u64::MAX` while it waits for good; 0 when none waits.
    parked: AtomicU64,
}

impl Model {
    fn park_until(&self, until: u64) {
        self.parked.store(until, SeqCst);
        while self.clock.now_ms() < until && !self.shared.release.load(SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.parked.store(0, SeqCst);
    }

    fn call(tool: &str, input: Value, step: u32) -> ModelStream {
        let call = ContentBlock::tool_use(format!("call-{step}"), tool, input);
        let events = [
            ModelEvent::Block(call),
            ModelEvent::Stop(StopReason::ToolUse),
        ];
        Box::new(events.into_iter().map(Ok))
    }
}

impl ModelExecutor for Model {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let now = self.clock.now_ms();
        let last = request.messages.last();
        let last = last.map(|m| format!("{:?}", m.content)).unwrap_or_default();
        if last.contains(PROMPT) {
            self.turns.lock().unwrap().push(now);
            self.step.store(0, SeqCst);
            let mut leader = self.shared.leader.lock().unwrap();
            self.leads.store(leader.is_none(), SeqCst);
            leader.get_or_insert(self.label);
        }
        let step = self.step.fetch_add(1, SeqCst);
        let mut work = 0;
        if self.leads.load(SeqCst) {
            match self.shared.first {
                First::Lost => {
                    self.park_until(u64::MAX);
                    return Err(ModelError::Unavailable("its machine went down".into()));
                }
                First::Slow { steps, every } => {
                    if step < steps {
                        self.park_until(now + every);
                        // Each step its own, so no loop breaker takes it for a copy that's stuck.
                        let note =
                            json!({"path": format!("progress/{step}.txt"), "content": "on it"});
                        return Ok(Self::call("write_file", note, step));
                    }
                    work = steps;
                }
                First::Plain => {}
            }
        }
        if step == work {
            let late = self.shared.late_until.load(SeqCst);
            if late > 0 && !self.leads.load(SeqCst) {
                self.park_until(late);
            }
            let n = self.shared.effects.fetch_add(1, SeqCst) + 1;
            let effect = json!({"path": format!("{EFFECT}{n}.txt"),
                "content": format!("run {n} by {}", self.label)});
            return Ok(Self::call("write_file", effect, step));
        }
        SyntheticModel.complete(request, cancel)
    }
}

struct Twin {
    label: &'static str,
    machine: String,
    host: String,
    root: PathBuf,
    copies: Arc<Copies>,
    scheduler: Arc<BackgroundScheduler>,
    model: Arc<Model>,
    store: ArcStore,
    busy: Arc<AtomicBool>,
    tick: Option<JoinHandle<Vec<String>>>,
    next_beat: u64,
    next_tick: u64,
    /// Turns seen begun, and whether the tick under way began one.
    turns_seen: usize,
    in_turn: bool,
    /// When its last tick that ran the habit ended.
    finished_ms: Option<u64>,
}

impl Twin {
    fn health(&self, now: u64) -> (Health, Value) {
        let seen = report_at(&place(&self.root, &self.machine, &self.host), now);
        (health(&seen), seen)
    }

    fn turns(&self) -> Vec<u64> {
        self.model.turns.lock().unwrap().clone()
    }

    /// Whether its tick is done, or waits in the model for a time still to come.
    fn settled(&self, now: u64) -> bool {
        !self.busy.load(SeqCst) || self.model.parked.load(SeqCst) > now
    }
}

fn place(root: &Path, machine: &str, host: &str) -> Place {
    Place {
        bundle: root.to_path_buf(),
        remote: "origin".into(),
        machine: machine.into(),
        name: machine.into(),
        host: host.into(),
        vault: None,
    }
}

struct World {
    seed: u64,
    dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    shared: Arc<Shared>,
}

impl Drop for World {
    fn drop(&mut self) {
        // A call still in flight on a lost machine ends with the world.
        self.shared.release.store(true, SeqCst);
    }
}

impl World {
    fn new(seed: u64, first: First, blind: bool) -> Result<Self, String> {
        let world = Self {
            seed,
            dir: tempfile::tempdir().map_err(|e| e.to_string())?,
            clock: Arc::new(ManualClock::new(T0)),
            shared: Arc::new(Shared {
                first,
                leader: Mutex::default(),
                release: AtomicBool::new(false),
                effects: AtomicU32::new(0),
                late_until: AtomicU64::new(0),
            }),
        };
        let remote = world.dir.path().join("remote.git");
        std::fs::create_dir(&remote).map_err(|e| e.to_string())?;
        git(&remote, &["init", "-q", "--bare"])?;
        for (label, key) in [("a", "A"), ("b", if blind { "B" } else { "A" })] {
            world.bundle(label, key)?;
        }
        Ok(world)
    }

    fn root(&self, label: &str) -> PathBuf {
        self.dir.path().join(label).join("twin.ouro")
    }

    /// One machine's clone of the bundle: an hourly habit that has never run, `sync` on, and the
    /// key the copies share already in place.
    fn bundle(&self, label: &str, key: &str) -> Result<(), String> {
        let root = self.root(label);
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            std::fs::write(path, text).map_err(|e| e.to_string())
        };
        let agent = json!({
            "name": "twin",
            "outward": {"provider": "synthetic", "model": "synthetic-outward"},
            "inner": {"provider": "synthetic", "model": "synthetic-inner"},
            "sync": {"enabled": true},
        });
        write("agent.json", &agent.to_string())?;
        write(".gitignore", "state/\n")?;
        write("psyche/SOUL.md", "Kind.")?;
        write(
            "habits/pulse.md",
            &format!("---\ntitle: Pulse\ninterval: 1h\nstatus: active\n---\n{PROMPT}.\n"),
        )?;
        // 32 bytes, in base64 whose last character leaves no stray bits.
        write("state/copies.key", &format!("{}A=", key.repeat(42)))?;
        git(&root, &["init", "-q"])?;
        let remote = self.dir.path().join("remote.git");
        git(
            &root,
            &["remote", "add", "origin", &remote.to_string_lossy()],
        )
    }

    fn fail(&self, what: impl std::fmt::Display) -> String {
        format!(
            "host lost, seed {}: {what}\nreplay: OURO_SIM_SEED={} cargo test -p ouro-sim \
             host_lost -- --nocapture",
            self.seed, self.seed
        )
    }

    /// Starts the copy in `label`'s bundle as machine `machine` on host `host`. A copy that comes
    /// back first finds, as a restarted daemon does, that its old process was cut off in the run
    /// it was in.
    fn start(&self, label: &'static str, machine: &str, host: &str) -> Result<Twin, String> {
        let root = self.root(label);
        let clock: Arc<dyn Clock> = self.clock.clone();
        let daemon = Daemon::open(&root).map_err(|e| e.to_string())?;
        let daemon = Arc::new(daemon.with_clock(clock.clone()));
        let store = daemon.arc_store().map_err(|e| e.to_string())?;
        store.recover_incomplete(5).map_err(|e| e.to_string())?;
        let model = Arc::new(Model {
            label,
            clock: self.clock.clone(),
            shared: Arc::clone(&self.shared),
            turns: Mutex::default(),
            step: AtomicU32::new(0),
            leads: AtomicBool::new(false),
            parked: AtomicU64::new(0),
        });
        let asked = Arc::downgrade(&daemon);
        let copies = Arc::new(Copies::new(
            place(&root, machine, host),
            store.clone(),
            clock,
            Box::new(move || {
                asked
                    .upgrade()
                    .map_or_else(Here::default, |d| Here::of(&d, None))
            }),
            daemon.telemetry_sink(),
        ));
        daemon.set_copies(Arc::clone(&copies));
        let executor: Arc<dyn ModelExecutor> = model.clone();
        let scheduler = BackgroundScheduler::new(daemon, executor, SchedulerConfig::default());
        let now = self.clock.now_ms();
        Ok(Twin {
            label,
            machine: machine.into(),
            host: host.into(),
            root,
            copies,
            scheduler: Arc::new(scheduler),
            model,
            store,
            busy: Arc::default(),
            tick: None,
            next_beat: now,
            next_tick: now,
            turns_seen: 0,
            in_turn: false,
            finished_ms: None,
        })
    }

    /// Moves the clock on by `ms` for the copies that are up, each beating and ticking at its
    /// own times, as its daemon's threads would.
    fn pass(&self, ms: u64, up: &mut [&mut Twin]) -> Result<(), String> {
        for _ in 0..ms.div_ceil(STEP) {
            self.step(up)?;
        }
        Ok(())
    }

    fn step(&self, up: &mut [&mut Twin]) -> Result<(), String> {
        self.clock.advance(STEP);
        let now = self.clock.now_ms();
        for copy in up.iter_mut() {
            if now >= copy.next_beat {
                beat(copy, now);
            }
        }
        for copy in up.iter_mut() {
            if copy.tick.is_none() && now >= copy.next_tick {
                copy.busy.store(true, SeqCst);
                let (scheduler, busy) = (Arc::clone(&copy.scheduler), Arc::clone(&copy.busy));
                copy.tick = Some(std::thread::spawn(move || {
                    let errors = scheduler.tick().errors;
                    busy.store(false, SeqCst);
                    errors
                }));
            }
        }
        let deadline = Instant::now() + Duration::from_secs(120);
        while !up.iter().all(|c| c.settled(now)) {
            if Instant::now() > deadline {
                return Err(self.fail("a copy's tick neither ended nor waited for 120 s"));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        for copy in up.iter_mut() {
            // A daemon says at once that it began a run, and that it ended one.
            let turns = copy.model.turns.lock().unwrap().len();
            let mut kick = turns != copy.turns_seen;
            copy.in_turn |= kick;
            copy.turns_seen = turns;
            if !copy.busy.load(SeqCst)
                && let Some(tick) = copy.tick.take()
            {
                let errors = tick.join().map_err(|_| self.fail("a tick panicked"))?;
                if !errors.is_empty() {
                    return Err(self.fail(format!("{}'s tick: {errors:?}", copy.label)));
                }
                copy.next_tick = now + DEFAULT_SCHEDULER_TICK.as_millis() as u64;
                if std::mem::take(&mut copy.in_turn) {
                    copy.finished_ms = Some(now);
                    kick = true;
                }
            }
            if kick {
                beat(copy, now);
            }
        }
        Ok(())
    }

    /// The effect files in both machines' bundles, each as its writer wrote it.
    fn effects(&self) -> Vec<String> {
        fn walk(dir: &Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let (path, name) = (entry.path(), entry.file_name());
                if path.is_dir() && name != "state" && name != ".git" {
                    walk(&path, found);
                } else if name.to_string_lossy().starts_with(EFFECT) {
                    found.push(std::fs::read_to_string(&path).unwrap_or_default());
                }
            }
        }
        let mut found = Vec::new();
        for label in ["a", "b"] {
            walk(&self.root(label), &mut found);
        }
        found
    }
}

fn beat(copy: &mut Twin, now: u64) {
    copy.copies.beat();
    copy.next_beat = now + if copy.copies.alone() { LONE_LOOK } else { BEAT };
}

/// What a run measured, for the totals the test prints.
#[derive(Debug, Default)]
pub struct Proof {
    pub lost: bool,
    pub same_host: bool,
    /// From the machine going down to the other copy finishing the run.
    pub finished_after_ms: Option<u64>,
    /// From the first copy beginning the run to the other beginning it.
    pub taken_over_after_ms: Option<u64>,
    /// How long the slow copy took, making progress all the while.
    pub slow_run_ms: Option<u64>,
}

/// Two live copies, on two machines or on one as the seed set them up.
fn check_both_live(w: &World, view: &Twin, same_host: bool, now: u64) -> Result<(), String> {
    let (verdict, seen) = view.health(now);
    // These twins run habits without any connected senses.
    let want = if same_host {
        COPIES_ONE_MACHINE
    } else {
        COPIES_NOT_READY
    };
    if verdict.live.len() != 2 || verdict.problem != Some(want) {
        return Err(w.fail(format!("with both up, doctor said {verdict:?} of {seen}")));
    }
    Ok(())
}

/// The world holds one effect, the first write `by` asked for, and no other.
fn one_effect(w: &World, by: &str) -> Result<(), String> {
    let effects = w.effects();
    if effects == [format!("run 1 by {by}")] {
        return Ok(());
    }
    Err(w.fail(format!(
        "the tool ran {} time(s) in the world, where it should have run once, for {by}: \
         {effects:?}",
        effects.len()
    )))
}

pub fn run(seed: u64) -> Result<Proof, String> {
    run_with(seed, Control::None)
}

pub fn run_with(seed: u64, control: Control) -> Result<Proof, String> {
    let mut rng = SimRng::from_seed(SimRng::derive_seed(seed, "host_lost"));
    let lost = match control {
        Control::None => seed % 2 == 1,
        Control::LateFinish => true,
        Control::Blind => false,
    };
    let same_host = (seed / 2) % 2 == 1;
    let first = if lost {
        First::Lost
    } else if control == Control::Blind {
        First::Plain
    } else {
        // Each call well inside the 3 minutes, all of them together well past it.
        let every = rng.gen_range_u64(8, 25) * STEP;
        let steps = (SILENT + MINUTE).div_ceil(every) as u32 + rng.gen_range(0, 3) as u32;
        First::Slow { steps, every }
    };
    let w = World::new(seed, first, control == Control::Blind)?;
    let (host_a, host_b) = if same_host {
        ("host-1", "host-1")
    } else {
        ("host-1", "host-2")
    };
    let mut a = w.start("a", &format!("m{seed}-a"), host_a)?;
    // The second machine comes up a little after the first.
    w.pass(rng.gen_range_u64(0, 6) * STEP, &mut [&mut a])?;
    let mut b = w.start("b", &format!("m{seed}-b"), host_b)?;
    let mut proof = Proof {
        lost,
        same_host,
        ..Proof::default()
    };

    if control == Control::Blind {
        // Neither reads the other's note, so each runs the habit as if it were alone.
        while a.finished_ms.is_none() || b.finished_ms.is_none() {
            if w.clock.now_ms() > T0 + 15 * MINUTE {
                return Err(w.fail("copies that can't read each other didn't both run it"));
            }
            w.step(&mut [&mut a, &mut b])?;
        }
        one_effect(&w, "a")?;
        return Ok(proof);
    }

    // Until one of them takes the habit up.
    while w.shared.leader.lock().unwrap().is_none() {
        if w.clock.now_ms() > T0 + 10 * MINUTE {
            return Err(w.fail("neither copy took the habit up in 10 minutes"));
        }
        w.step(&mut [&mut a, &mut b])?;
    }
    let leader = w.shared.leader.lock().unwrap().unwrap_or_default();
    let (first, other) = if leader == "a" {
        (&mut a, &mut b)
    } else {
        (&mut b, &mut a)
    };
    let began = first.turns()[0];

    if !lost {
        let mut checked = false;
        while first.finished_ms.is_none() {
            if w.clock.now_ms() > began + 30 * MINUTE {
                return Err(w.fail("the slow copy never finished"));
            }
            w.step(&mut [&mut *first, &mut *other])?;
            if !checked && w.clock.now_ms() >= began + BEAT + STEP {
                check_both_live(&w, other, same_host, w.clock.now_ms())?;
                checked = true;
            }
        }
        let took = first.finished_ms.unwrap_or_default() - began;
        proof.slow_run_ms = Some(took);
        if took < SILENT {
            return Err(w.fail(format!("the slow run took {took} ms, inside the 3 minutes")));
        }
        w.pass(3 * MINUTE, &mut [&mut *first, &mut *other])?;
        if !other.turns().is_empty() {
            return Err(w.fail(format!(
                "a copy making progress for {took} ms was taken over: the other began runs at \
                 {:?}",
                other.turns()
            )));
        }
        one_effect(&w, first.label)?;
        return Ok(proof);
    }

    // Its machine stays up a while with the call in flight, then goes down.
    w.pass(
        rng.gen_range_u64(0, 25) * STEP,
        &mut [&mut *first, &mut *other],
    )?;
    let lost_at = w.clock.now_ms();
    check_both_live(&w, other, same_host, lost_at)?;
    if control == Control::LateFinish {
        w.shared
            .late_until
            .store(lost_at + BOUND + 2 * STEP, SeqCst);
    }
    while other.finished_ms.is_none() {
        if w.clock.now_ms() > lost_at + 10 * MINUTE {
            return Err(w.fail("the other copy never finished the run"));
        }
        w.step(&mut [&mut *other])?;
    }
    let finished = other.finished_ms.unwrap_or_default();
    let taken = other.turns().first().copied().unwrap_or_default();
    proof.finished_after_ms = Some(finished - lost_at);
    proof.taken_over_after_ms = Some(taken.saturating_sub(began));
    if taken < began + SILENT {
        return Err(w.fail(format!(
            "the other copy began the run {} ms after the first did, inside the 3 minutes",
            taken.saturating_sub(began)
        )));
    }
    if finished > lost_at + BOUND {
        return Err(w.fail(format!(
            "the other copy finished the run {} ms after the machine went down, past the bound",
            finished - lost_at
        )));
    }
    one_effect(&w, other.label)?;
    let latest = other.store.latest_habit_receipt("pulse").ok().flatten();
    let outcome = latest.map(|r| r.outcome).unwrap_or_default();
    if other.turns().len() != 1 || first.turns().len() != 1 || outcome != "completed" {
        return Err(w.fail(format!(
            "after the takeover the runs began at {:?} and {:?}, and the receipt says \
             {outcome:?}",
            first.turns(),
            other.turns()
        )));
    }

    // Past doctor's window for the lost copy's last note, the agent has one copy left.
    let window_ends = lost_at + DOCTOR_WINDOW + BEAT;
    w.pass(
        window_ends.saturating_sub(w.clock.now_ms()),
        &mut [&mut *other],
    )?;
    let (verdict, seen) = other.health(w.clock.now_ms());
    if verdict.problem != Some(COPIES_TOO_FEW) || verdict.live != [other.machine.clone()] {
        return Err(w.fail(format!(
            "with one copy left, doctor said {verdict:?} of {seen}"
        )));
    }

    // The lost machine comes back, cut off in that run, and doesn't run it again.
    let mut back = w.start(first.label, &first.machine, &first.host)?;
    w.pass(5 * MINUTE, &mut [&mut back, &mut *other])?;
    check_both_live(&w, other, same_host, w.clock.now_ms())?;
    if !back.turns().is_empty() || other.turns().len() != 1 {
        return Err(w.fail(format!(
            "after the lost copy came back it began runs at {:?}, the other at {:?}",
            back.turns(),
            other.turns()
        )));
    }
    one_effect(&w, other.label)?;
    // The call in flight on the lost machine ends with the world; nothing waits for it.
    first.tick = None;
    Ok(proof)
}
