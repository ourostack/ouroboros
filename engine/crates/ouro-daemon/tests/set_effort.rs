//! `set_effort`: a turn and a child it starts each choose how hard they think, and the next turn
//! starts from the lane's setting.

use ouro_core::Effort;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

/// Follows a script: each request takes the next step, which calls a tool or, once the script is
/// out, says it is done.
struct Scripted {
    script: std::sync::Mutex<std::collections::VecDeque<(&'static str, Value)>>,
    seen: std::sync::Mutex<Vec<ouro_core::ModelRequest>>,
}

impl Scripted {
    fn new(script: Vec<(&'static str, Value)>) -> Self {
        Self {
            script: std::sync::Mutex::new(script.into()),
            seen: std::sync::Mutex::default(),
        }
    }

    fn efforts(&self) -> Vec<Option<Effort>> {
        self.seen.lock().unwrap().iter().map(|r| r.effort).collect()
    }
}

impl ouro_core::ModelExecutor for Scripted {
    fn complete(
        &self,
        r: &ouro_core::ModelRequest,
        _: &ouro_core::CancelToken,
    ) -> Result<ouro_core::ModelStream, ouro_core::ModelError> {
        use ouro_core::{ContentBlock, ModelEvent, StopReason};
        let mut seen = self.seen.lock().unwrap();
        seen.push(r.clone());
        let id = format!("call_{}", seen.len());
        let events = match self.script.lock().unwrap().pop_front() {
            Some((name, input)) => vec![
                Ok(ModelEvent::Block(ContentBlock::tool_use(id, name, input))),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ],
            None => vec![
                Ok(ModelEvent::TextDelta("done".into())),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ],
        };
        Ok(Box::new(events.into_iter()))
    }
}

fn thinker(dir: &Path, provider: &str, model: &str) -> ouro_daemon::Daemon {
    let root = dir.join("thinker.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    let lane = json!({"provider": provider, "model": model, "effort": "low"});
    let agent = json!({"name": "thinker", "outward": lane, "inner": lane});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "I keep promises.").unwrap();
    ouro_daemon::Daemon::open(&root).unwrap()
}

fn pip_asks(d: &ouro_daemon::Daemon, model: &Scripted) -> String {
    let mut req = ouro_daemon::TurnRequest::new("pip", "A two-line puzzle.");
    req.trust = ouro_core::Trust::Family;
    d.run_turn(&req, model).unwrap();
    format!("{:?}", model.seen.lock().unwrap().last().unwrap().messages)
}

#[test]
fn a_turn_can_raise_its_own_effort() {
    let dir = tempfile::tempdir().unwrap();
    let d = thinker(dir.path(), "synthetic", "synthetic-1");
    let model = Scripted::new(vec![
        ("set_effort", json!({"effort": "high"})),
        ("list_skills", json!({})),
        ("set_effort", json!({"effort": "medium", "for": "turn"})),
        ("list_skills", json!({})),
        ("set_effort", json!({"effort": "sideways"})),
    ]);
    let said = pip_asks(&d, &model);
    assert!(
        said.contains(
            "Effort is high for your next step on synthetic-1. Then it goes back to what it was."
        ),
        "{said}"
    );
    let (low, medium, high) = (Some(Effort::Low), Some(Effort::Medium), Some(Effort::High));
    assert_eq!(model.efforts(), [low, high, low, medium, medium, medium]);
}

#[test]
fn the_next_turn_starts_from_the_lanes_setting() {
    let dir = tempfile::tempdir().unwrap();
    let d = thinker(dir.path(), "synthetic", "synthetic-1");
    let model = Scripted::new(vec![(
        "set_effort",
        json!({"effort": "high", "for": "turn"}),
    )]);
    pip_asks(&d, &model);
    pip_asks(&d, &model);
    let low = Some(Effort::Low);
    assert_eq!(model.efforts(), [low, Some(Effort::High), low]);
}

#[test]
fn a_model_without_effort_says_so() {
    // The second model may have one, but its provider's requests carry none.
    for (provider, name) in [("openai", "gpt-4o"), ("minimax", "MiniMax-M3")] {
        let dir = tempfile::tempdir().unwrap();
        let d = thinker(dir.path(), provider, name);
        let model = Scripted::new(vec![("set_effort", json!({"effort": "high"}))]);
        let said = pip_asks(&d, &model);
        let none = format!("{name} has no effort setting");
        assert!(said.contains(&none), "{said}");
        assert_eq!(model.efforts(), [Some(Effort::Low); 2]);
    }
}

/// Pip's agent raises its effort and starts a child, which lowers its own.
struct TwoMinds(std::sync::Mutex<Vec<(bool, Option<Effort>, bool)>>);

impl ouro_core::ModelExecutor for TwoMinds {
    fn complete(
        &self,
        r: &ouro_core::ModelRequest,
        _: &ouro_core::CancelToken,
    ) -> Result<ouro_core::ModelStream, ouro_core::ModelError> {
        use ouro_core::{ContentBlock, ModelEvent, StopReason};
        let child = format!("{:?}", r.messages[0]).contains("Look at Kit's list.");
        let offered = r.tools.iter().any(|t| t.name == "set_effort");
        let mut seen = self.0.lock().unwrap();
        seen.push((child, r.effort, offered));
        let nth = seen.iter().filter(|(who, ..)| *who == child).count();
        let call = match (child, nth) {
            (false, 1) => Some(("set_effort", json!({"effort": "high", "for": "turn"}))),
            (false, 2) => Some(("subagent_spawn", json!({"task": "Look at Kit's list."}))),
            (true, 1) => Some(("set_effort", json!({"effort": "medium", "for": "turn"}))),
            _ => None,
        };
        let events = match call {
            Some((name, input)) => vec![
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    format!("call_{}", seen.len()),
                    name,
                    input,
                ))),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ],
            None => vec![
                Ok(ModelEvent::TextDelta("done".into())),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ],
        };
        Ok(Box::new(events.into_iter()))
    }
}

#[test]
fn a_childs_effort_is_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let d = thinker(dir.path(), "synthetic", "synthetic-1");
    let model = Arc::new(TwoMinds(std::sync::Mutex::default()));
    let mut req = ouro_daemon::TurnRequest::new("pip", "Have Kit's list looked at.");
    req.trust = ouro_core::Trust::Family;
    d.run_turn_arc(&req, model.clone()).unwrap();
    let efforts = |child: bool| -> Vec<Option<Effort>> {
        let seen = model.0.lock().unwrap();
        let theirs = seen.iter().filter(|(who, ..)| *who == child);
        theirs.map(|(_, effort, _)| *effort).collect()
    };
    let give_up = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while efforts(true).len() < 2 {
        assert!(std::time::Instant::now() < give_up, "{:?}", efforts(true));
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let (low, medium, high) = (Some(Effort::Low), Some(Effort::Medium), Some(Effort::High));
    assert_eq!(efforts(true), [low, medium]);
    let own = efforts(false);
    assert_eq!(own[0], low);
    assert!(own[1..].iter().all(|effort| *effort == high), "{own:?}");
    assert!(model.0.lock().unwrap().iter().all(|(.., offered)| *offered));
}
