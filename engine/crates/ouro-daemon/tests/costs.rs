//! What the agent's work costs: by job, account and model, never zero for a price nobody knows,
//! and told when a job suddenly costs far more than it usually does.

use ouro_arc::parse_iso8601_utc_ms;
use ouro_core::policy::ApprovalAnswer;
use ouro_core::{
    CancelToken, Clock, Effect, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust, Usage,
};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest, run_habit_now_on_daemon};
use serde_json::{Value, json};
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

/// A tool its person must approve.
struct SendMoney;

impl ToolExecutor for SendMoney {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let tool = ToolDescriptor::new("send_money", "Send money.", json!({"type": "object"}));
        vec![tool.with_effect(Effect::Consequential, true)]
    }

    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        ToolOutcome::ok("sent")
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
    let habit = "---\ntitle: Tidy\ncadence: 1d\nstatus: active\n---\nTidy the notes.\n";
    std::fs::write(root.join("habits/tidy.md"), habit).unwrap();
    let start = parse_iso8601_utc_ms("2026-12-10T02:31:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(start));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let daemon = daemon.with_extra_tools(Arc::new(SendMoney));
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
