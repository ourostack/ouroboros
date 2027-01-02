//! What the agent's work costs: by job, account and model, never zero for a price nobody knows,
//! and told when a job suddenly costs far more than it usually does.

use ouro_arc::parse_iso8601_utc_ms;
#[cfg(unix)]
use ouro_arc::{InboundEvent, TurnStatus};
use ouro_core::policy::ApprovalAnswer;
use ouro_core::{
    CancelToken, Clock, ContentBlock, Effect, ManualClock, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, StopReason, ToolCall, ToolContext, ToolDescriptor, ToolExecutor,
    ToolOutcome, Trust, Usage,
};
#[cfg(unix)]
use ouro_daemon::{ControlConfig, ControlServer};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest, run_habit_now_on_daemon};
use ouro_sense_host::identity::{GroupChat, Participant};
use serde_json::{Value, json};
#[cfg(unix)]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

const MINUTE: u64 = 60_000;
const DAY: u64 = 24 * 60 * MINUTE;

/// Answers as the synthetic model does, as a call to `model` on `account`.
struct Metered {
    account: &'static str,
    model: &'static str,
    usage: Option<Usage>,
    told: Mutex<Vec<String>>,
}

impl Metered {
    fn new(account: &'static str, model: &'static str, usage: Option<Usage>) -> Arc<Self> {
        Arc::new(Self {
            account,
            model,
            usage,
            told: Mutex::default(),
        })
    }

    /// The cost lines its newest request holds.
    fn told(&self) -> Vec<String> {
        let told = self.told.lock().unwrap();
        let lines = told.last().unwrap().lines();
        lines
            .filter(|line| line.starts_with("cost jump"))
            .map(str::to_owned)
            .collect()
    }
}

impl ModelExecutor for Metered {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let last = request.messages.last().unwrap();
        self.told.lock().unwrap().push(last.text());
        let call = cancel.dispatch_model(self.model, None, Some(self.account));
        let said = SyntheticModel.complete(request, cancel)?;
        let used = self.usage.map(|usage| Ok(ModelEvent::Usage(usage)));
        let said = said.filter(|event| !matches!(event, Ok(ModelEvent::Usage(_))));
        Ok(call.stream(Box::new(used.into_iter().chain(said))))
    }
}

/// Keeps finding one more thing to check, for `calls` calls of `minutes` each, every one reading
/// more than the one before. A request that doesn't say `BUSY` gets the synthetic model's answer.
struct Busy {
    clock: Arc<ManualClock>,
    minutes: u64,
    calls: u64,
    /// For each call, the minutes since the first and the cost lines its request holds.
    heard: Mutex<Vec<(u64, Vec<String>)>>,
}

const BUSY: &str = "Keep checking";

impl Busy {
    fn new(w: &World, minutes: u64, calls: u64) -> Arc<Self> {
        Arc::new(Self {
            clock: w.clock.clone(),
            minutes,
            calls,
            heard: Mutex::default(),
        })
    }

    /// The cost lines of the whole turn, each with the minute it came. The turn made all its calls.
    fn told(&self) -> Vec<(u64, String)> {
        let heard = self.heard.lock().unwrap();
        assert_eq!(heard.len() as u64, self.calls, "the turn was cut short");
        let lines = &heard.last().unwrap().1;
        let came = |n: usize| heard.iter().find(|(_, held)| held.len() > n).unwrap().0;
        let each = lines.iter().enumerate();
        each.map(|(n, line)| (came(n), line.clone())).collect()
    }
}

impl ModelExecutor for Busy {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let texts: Vec<String> = (request.messages.iter())
            .flat_map(|m| m.content.iter())
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        if !texts
            .iter()
            .any(|text| text.contains(BUSY) && !text.starts_with("/tool"))
        {
            return SyntheticModel.complete(request, cancel);
        }
        let cost = texts
            .into_iter()
            .filter(|text| text.starts_with("[harness: now] cost"));
        let mut heard = self.heard.lock().unwrap();
        let n = heard.len() as u64;
        heard.push((n * self.minutes, cost.collect()));
        let call = cancel.dispatch_model("claude-opus-5-6", None, Some("anthropic"));
        self.clock.advance(self.minutes * MINUTE);
        let (said, stop) = if n + 1 < self.calls {
            let look = ContentBlock::tool_use(format!("look-{n}"), "look", json!({"at": n}));
            (ModelEvent::Block(look), StopReason::ToolUse)
        } else {
            (
                ModelEvent::TextDelta("All checked.".into()),
                StopReason::EndTurn,
            )
        };
        let usage = ModelEvent::Usage(used(50_000 + n * 10_000, 1_000).unwrap());
        let events = [said, usage, ModelEvent::Stop(stop)];
        Ok(call.stream(Box::new(events.into_iter().map(Ok))))
    }
}

/// A tool its person must approve, and one that only looks.
struct OwnTools;

impl ToolExecutor for OwnTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let tool = |name, what| ToolDescriptor::new(name, what, json!({"type": "object"}));
        vec![
            tool("send_money", "Send money.").with_effect(Effect::Consequential, true),
            tool("look", "Look at one more thing.").with_effect(Effect::Read, false),
        ]
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        ToolOutcome::ok(format!("done: {}", call.input))
    }
}

struct World {
    _dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    daemon: Daemon,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("spender.ouro");
    for dir in ["psyche", "habits"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "spender", "outward": lane, "inner": lane});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "I keep promises.").unwrap();
    let habit =
        "---\ntitle: Tidy\ncadence: 1d\nstatus: active\n---\nTidy the notes. Keep checking.\n";
    std::fs::write(root.join("habits/tidy.md"), habit).unwrap();
    let start = parse_iso8601_utc_ms("2026-12-10T02:31:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(start));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let daemon = daemon.with_extra_tools(Arc::new(OwnTools));
    World {
        _dir: dir,
        clock,
        daemon,
    }
}

impl World {
    fn chat(&self, session: &str, trust: Trust, text: &str, model: &Metered) {
        let mut turn = TurnRequest::new(session, text);
        turn.trust = trust;
        // Two turns at one moment would be the same turn.
        self.clock.advance(10);
        self.daemon.run_turn(&turn, model).unwrap();
    }

    fn tidy(&self, model: &Arc<Metered>) {
        let model = Arc::clone(model) as Arc<dyn ModelExecutor>;
        run_habit_now_on_daemon(&self.daemon, model, "tidy").unwrap();
    }

    fn costs(&self) -> Value {
        // A call of its own, on a model whose cost no test looks at.
        let asks = Metered::new("minimax", "MiniMax-M3", None);
        self.chat("asks", Trust::Family, "/tool costs {}", &asks);
        serde_json::from_str(&self.answer("asks")).unwrap()
    }

    /// What the newest tool call in `session` answered.
    fn answer(&self, session: &str) -> String {
        let arc = self.daemon.arc_store().unwrap();
        let saved = arc.session_history_blob(session).unwrap().unwrap();
        let history: Vec<Value> = serde_json::from_str(&saved).unwrap();
        let blocks = history.iter().rev().filter_map(|m| m["content"].as_array());
        let answer = blocks.flatten().find(|b| b["type"] == "tool_result");
        answer.unwrap()["content"].as_str().unwrap().to_owned()
    }
}

fn row<'a>(period: &'a Value, by: &str, name: &str) -> &'a Value {
    let rows = period[format!("by_{by}")].as_array().unwrap();
    rows.iter()
        .find(|row| row[by] == name)
        .unwrap_or_else(|| panic!("no {by} {name} in {period}"))
}

fn used(input: u64, output: u64) -> Option<Usage> {
    Some(Usage {
        input_tokens: input,
        output_tokens: output,
        ..Usage::default()
    })
}

#[test]
fn a_job_shows_what_it_cost() {
    let w = world();
    // $4 and $20 for a million tokens.
    let opus = Metered::new("anthropic", "claude-opus-5-6", used(100_000, 10_000));
    w.tidy(&opus);
    w.clock.advance(3 * DAY);
    w.tidy(&opus);
    let sol = Metered::new("github-copilot", "gpt-5.6-sol", used(50_000, 0));
    w.chat("cli", Trust::Family, "hello", &sol);
    let costs = w.costs();

    let habit = row(&costs["this_month"], "job", "habit:tidy");
    assert_eq!(habit["calls"], 2);
    assert_eq!(habit["usd"], 1.2);
    assert_eq!(habit["tokens"]["output"], 20_000);
    assert_eq!(row(&costs["today"], "job", "habit:tidy")["usd"], 0.6);
    assert_eq!(row(&costs["today"], "job", "cli")["usd"], 0.2);
    assert_eq!(
        row(&costs["today"], "account", "github-copilot")["usd"],
        0.2
    );
    assert_eq!(
        row(&costs["this_month"], "model", "claude-opus-5-6")["usd"],
        1.2
    );
    assert_eq!(costs["this_month"]["by_job"][0]["job"], "habit:tidy");

    w.chat("sam", Trust::Friend, "/tool costs {}", &sol);
    let refused = w.answer("sam");
    assert!(!refused.contains("habit:tidy"), "{refused}");
}

#[test]
fn a_sub_agents_calls_and_those_after_an_approval_are_the_jobs_own() {
    let w = world();
    let model = Metered::new("anthropic", "claude-opus-5-6", used(1_000, 0));
    let shared = || Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let ask = |text: String| {
        w.clock.advance(10);
        let turn = TurnRequest::new("cli", &text);
        w.daemon.run_turn_arc(&turn, shared()).unwrap();
        serde_json::from_str::<Value>(&w.answer("cli")).unwrap()
    };
    let child = ask(format!("/tool subagent_spawn {}", json!({"task": "hello"})));
    let wait = json!({"id": child["id"], "timeout_ms": 60_000});
    let waited = ask(format!("/tool subagent_wait {wait}"));
    assert_eq!(waited["status"], "completed", "{waited}");
    let costs = w.costs();
    // Two for each turn and one for the sub-agent.
    assert_eq!(row(&costs["today"], "job", "cli")["calls"], 5);
    let jobs = costs["today"]["by_job"].as_array().unwrap();
    assert_eq!(jobs.len(), 2, "{jobs:?}");

    w.chat("pay", Trust::Family, "/tool send_money {}", &model);
    let asked = w.daemon.arc_store().unwrap().list_approvals(None).unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(row(&w.costs()["today"], "job", "pay")["calls"], 1);
    let yes = ApprovalAnswer {
        checkpoint_id: asked[0].id.clone(),
        digest: asked[0].digest.clone(),
        approved: true,
        actor_trust: Trust::Family,
    };
    let lane = TurnRequest::new("pay", "").lane;
    (w.daemon.decide_approval(&yes, None, lane, &*model)).unwrap();
    assert_eq!(row(&w.costs()["today"], "job", "pay")["calls"], 2);
}

#[test]
fn an_unknown_price_is_not_shown_as_zero() {
    let w = world();
    let new = Metered::new("github-copilot", "brand-new-1", used(1_000, 1_000));
    w.chat("cli", Trust::Family, "hello", &new);
    let costs = w.costs();
    let job = row(&costs["today"], "job", "cli");
    assert_eq!(job["usd"], "unknown");
    assert_eq!(job["tokens"]["input"], 1_000);
    // A provider that reports no tokens leaves both unknown.
    let asks = row(&costs["today"], "job", "asks");
    assert_eq!([&asks["usd"], &asks["tokens"]], ["unknown", "unknown"]);

    // Next to a known one it says how many calls the sum leaves out.
    let opus = Metered::new("anthropic", "claude-opus-5-6", used(100_000, 0));
    w.chat("cli", Trust::Family, "hello", &opus);
    let costs = w.costs();
    let job = row(&costs["today"], "job", "cli");
    assert_eq!(job["usd"], 0.4);
    assert_eq!(job["calls_with_unknown_price"], 1);
}

#[test]
fn a_cost_that_jumps_names_its_job() {
    let w = world();
    let model = Metered::new("anthropic", "claude-opus-5-6", used(50_000, 1_000));
    // Once a night for a week.
    for _ in 0..7 {
        w.tidy(&model);
        assert_eq!(model.told(), [""; 0]);
        w.clock.advance(DAY);
    }
    // Then it loops: twenty times an hour.
    let began = w.clock.now_ms();
    while model.told().is_empty() {
        assert!(
            w.clock.now_ms() < began + 60 * MINUTE,
            "not told within the hour"
        );
        w.clock.advance(3 * MINUTE);
        w.tidy(&model);
    }
    let told = model.told();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("`habit:tidy` made 1"), "{told:?}");
    assert!(told[0].contains("at list prices"), "{told:?}");

    // Once is enough for the habit. A chat later that morning hears it too, and a guest doesn't,
    // nor a group that isn't all Family.
    w.clock.advance(3 * MINUTE);
    w.tidy(&model);
    assert_eq!(model.told(), [""; 0]);
    w.clock.advance(5 * 60 * MINUTE);
    w.chat("sam", Trust::Friend, "good morning", &model);
    assert_eq!(model.told(), [""; 0]);
    let mut group = TurnRequest::new("club", "good morning");
    group.trust = Trust::Family;
    group.group = Some(Default::default());
    w.daemon.run_turn(&group, &*model).unwrap();
    assert_eq!(model.told(), [""; 0]);
    w.chat("cli", Trust::Family, "good morning", &model);
    assert!(
        model.told()[0].contains("`habit:tidy`"),
        "{:?}",
        model.told()
    );
}

#[test]
fn a_turn_that_loops_for_an_hour_is_told_of_its_own_cost() {
    let w = world();
    let usual = Metered::new("anthropic", "claude-opus-5-6", used(50_000, 1_000));
    for _ in 0..7 {
        w.tidy(&usual);
        w.clock.advance(DAY);
    }
    // One turn, and nothing else starts.
    let busy = Busy::new(&w, 3, 60);
    let shared = Arc::clone(&busy) as Arc<dyn ModelExecutor>;
    let run = run_habit_now_on_daemon(&w.daemon, shared, "tidy").unwrap();
    assert_eq!(run.status, "completed");
    let told = busy.told();
    let jumps: Vec<_> = (told.iter())
        .filter(|(_, line)| line.contains("cost jump: the job of this turn made"))
        .collect();
    assert_eq!(jumps.len(), 1, "{told:?}");
    assert!(jumps[0].0 <= 60, "{told:?}");
    assert!(jumps[0].1.contains("times its usual hour"), "{told:?}");
    // Its next turn that day isn't told again.
    let next = Busy::new(&w, 1, 5);
    let shared = Arc::clone(&next) as Arc<dyn ModelExecutor>;
    run_habit_now_on_daemon(&w.daemon, shared, "tidy").unwrap();
    assert_eq!(next.told(), []);
    w.tidy(&usual);
    assert_eq!(usual.told(), [""; 0]);
}

#[test]
fn a_long_turn_that_gets_somewhere_hears_once_what_it_has_used() {
    let w = world();
    let chat = |session: &str, trust, text: &str, model: &Arc<Busy>| {
        w.clock.advance(10);
        let mut turn = TurnRequest::new(session, text);
        turn.trust = trust;
        let shared = Arc::clone(model) as Arc<dyn ModelExecutor>;
        w.daemon.run_turn_arc(&turn, shared).unwrap();
    };
    let long = || Busy::new(&w, 10, 11);
    // Three calls of 51,000, 61,000 and 71,000 tokens, at $4 and $20 for a million.
    let once = |busy: &Busy| {
        let told = busy.told();
        assert_eq!(told.len(), 1, "{told:?}");
        let (minute, line) = &told[0];
        assert_eq!(*minute, 30, "{line}");
        for part in ["3 model calls", "30 minutes", "183K tokens, $0.78"] {
            assert!(line.contains(part), "{part}: {line}");
        }
        line.clone()
    };

    let short = Busy::new(&w, 10, 3);
    chat("quick", Trust::Family, BUSY, &short);
    assert_eq!(short.told(), []);

    let family = long();
    chat("cli", Trust::Family, BUSY, &family);
    assert!(once(&family).contains("`costs`"));

    // Another agent's small question, at a trust that may not call `costs`.
    let guest = long();
    chat("peer", Trust::Friend, BUSY, &guest);
    let line = once(&guest);
    assert!(
        line.contains("not for the chat") && !line.contains("`costs`"),
        "{line}"
    );

    // Family asks, and someone else reads the answer.
    let group = long();
    w.clock.advance(10);
    let mut turn = TurnRequest::new("group", BUSY);
    turn.trust = Trust::Family;
    turn.group = Some(GroupChat {
        name: None,
        participants: vec![Participant {
            handle: "+15550100001".into(),
            friend: None,
            saved: None,
        }],
    });
    let shared = Arc::clone(&group) as Arc<dyn ModelExecutor>;
    w.daemon.run_turn_arc(&turn, shared).unwrap();
    assert!(once(&group).contains("not for the chat"));

    // The first look at finished work hears nothing else of what goes on.
    let look = long();
    chat("scheduled:first-look-job-1", Trust::Family, BUSY, &look);
    assert!(once(&look).contains("not for the chat"));

    let child = long();
    let spawn = format!("/tool subagent_spawn {}", json!({"task": BUSY}));
    chat("lead", Trust::Family, &spawn, &child);
    let id = serde_json::from_str::<Value>(&w.answer("lead")).unwrap()["id"].clone();
    let wait = json!({"id": id, "timeout_ms": 60_000});
    chat(
        "lead",
        Trust::Family,
        &format!("/tool subagent_wait {wait}"),
        &child,
    );
    once(&child);
}

#[cfg(unix)]
/// A [`Busy`] whose second call in each daemon stays open until that daemon is being replaced.
struct Updated {
    busy: Arc<Busy>,
    asked: mpsc::Sender<()>,
    replaced: Mutex<mpsc::Receiver<()>>,
}

#[cfg(unix)]
impl ModelExecutor for Updated {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let said = self.busy.complete(request, cancel)?;
        let calls = self.busy.heard.lock().unwrap().len();
        if calls.is_multiple_of(2) && (calls as u64) < self.busy.calls {
            self.asked.send(()).unwrap();
            let replaced = self.replaced.lock().unwrap();
            replaced.recv_timeout(crate::patience::PATIENCE).unwrap();
        }
        Ok(said)
    }
}

/// Only there does a daemon let its turns go for an update.
#[cfg(unix)]
#[test]
fn a_long_turn_that_was_restarted_hears_what_it_has_used_since_it_began() {
    let w = world();
    let root = w.daemon.bundle().root().to_path_buf();
    // A server runs due habits beside the turn, and both would ask the same model.
    std::fs::remove_file(root.join("habits/tidy.md")).unwrap();
    let paused = "---\ncadence: 30m\nstatus: paused\npause_reason: Testing one turn alone\n\
                  pause_until: permanent\n---\nBeat.\n";
    std::fs::write(root.join("habits/heartbeat.md"), paused).unwrap();
    let store = w.daemon.arc_store().unwrap();
    let open = || {
        let daemon = Daemon::open(&root).unwrap().with_clock(w.clock.clone());
        Arc::new(daemon.with_extra_tools(Arc::new(OwnTools)))
    };
    let key = "mcp-v1:cli:1";
    let mut turn = TurnRequest::new("cli", BUSY);
    turn.trust = Trust::Family;
    turn.inbound_key = Some(key.into());
    let payload = serde_json::to_value(&turn).unwrap();
    let event = InboundEvent {
        transport: "test",
        idempotency_key: key,
        payload: &payload,
    };
    store.record_inbound(&event, w.clock.now_ms()).unwrap();
    // It waits longer than a long turn takes before its first daemon gets to it.
    w.clock.advance(40 * MINUTE);

    // Four daemons, and 20 minutes in each.
    let busy = Busy::new(&w, 10, 8);
    let other = Metered::new("anthropic", "claude-opus-5-6", used(500_000, 1_000));
    let status = || store.poll_turn_attempt(key).unwrap().unwrap().status;
    for daemon in 1..=4 {
        // All of them are this process, and only a turn whose process has gone is taken up.
        let gone = json!({"boot": "gone", "owner_pid": 999_999_999, "owner_start": 0});
        store.set_turn_owner(key, &gone).unwrap();
        let (asked, at_second) = mpsc::channel();
        let (replace, replaced) = mpsc::channel();
        let model = Arc::new(Updated {
            busy: Arc::clone(&busy),
            asked,
            replaced: Mutex::new(replaced),
        });
        let server = ControlServer::start(open(), model, None, ControlConfig::default()).unwrap();
        if daemon == 4 {
            crate::patience::until("the turn ends", || status() == TurnStatus::Completed);
            break;
        }
        at_second.recv_timeout(crate::patience::PATIENCE).unwrap();
        std::thread::scope(|s| {
            let client = server.client();
            let letting = s.spawn(move || client.let_go(crate::patience::PATIENCE).unwrap());
            crate::patience::until("it lets go", || server.is_letting_go());
            replace.send(()).unwrap();
            assert_eq!(letting.join().unwrap()["still"], 0);
        });
        assert_eq!(status(), TurnStatus::Pending);
        drop(server);
        // Another turn of the same chat comes in between. What it uses is its own.
        w.chat("cli", Trust::Family, "hello", &other);
    }

    let told = busy.told();
    assert_eq!(told.len(), 1, "{told:?}");
    let (minute, line) = &told[0];
    assert_eq!(*minute, 30, "{line}");
    for part in ["3 model calls", "30 minutes", "183K tokens, $0.78"] {
        assert!(line.contains(part), "{part}: {line}");
    }
}

#[test]
fn a_turn_that_goes_on_after_an_approval_is_told_of_its_own_cost() {
    let w = world();
    let usual = Metered::new("anthropic", "claude-opus-5-6", used(50_000, 1_000));
    for _ in 0..7 {
        w.chat("pay", Trust::Family, BUSY, &usual);
        w.clock.advance(DAY);
    }
    w.chat("pay", Trust::Family, "/tool send_money {}", &usual);
    let asked = w.daemon.arc_store().unwrap().list_approvals(None).unwrap();
    let yes = ApprovalAnswer {
        checkpoint_id: asked[0].id.clone(),
        digest: asked[0].digest.clone(),
        approved: true,
        actor_trust: Trust::Family,
    };
    // All in one moment: the fake clock would run past the approval's lease, which renews in real
    // time.
    let approved = Busy::new(&w, 0, 40);
    let lane = TurnRequest::new("pay", "").lane;
    (w.daemon.decide_approval(&yes, None, lane, &*approved)).unwrap();
    let told = approved.told();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].1.contains("cost jump: the job of this turn made"));
}
