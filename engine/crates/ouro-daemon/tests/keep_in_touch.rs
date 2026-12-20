//! A sense turn that answers one person on a chat keeps in touch: once they have waited 15 s
//! with nothing from the agent, its next work call is held until it speaks. Group chats, turns
//! that can't reach the conversation mid-turn, people the agent may not message, and chats with
//! one reply per turn are left alone.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_core::{
    CancelToken, Clock, ManualClock, ModelEvent, StopReason, ToolCall, ToolContext, ToolDescriptor,
    ToolExecutor, ToolOutcome, Trust,
};
use ouro_daemon::{Daemon, DaemonTurnRunner};
use ouro_mind::LaneName;
use ouro_mind::testing::ScriptedModel;
use ouro_sense_host::identity::{BoundSender, GroupChat};
use ouro_sense_host::runner::{ReplyTo, TurnReply, TurnRequest as SenseTurnRequest, TurnRunner};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// 2026-12-20T09:42:00Z.
const NOW: u64 = 1_797_759_720_000;
const CHAT: &str = "chat-sam";

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("steady.ouro");
    write(&root, ".gitignore", "state/\n");
    write(
        &root,
        "agent.json",
        &json!({
            "name": "steady",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}},
        })
        .to_string(),
    );
    write(&root, "psyche/SOUL.md", "Keep people posted.");
    root
}

/// `lookup`, a read that logs each run.
#[derive(Default)]
struct Lookup {
    ran: Mutex<u32>,
}

impl ToolExecutor for Lookup {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![ToolDescriptor::new(
            "lookup",
            "find options",
            json!({"type": "object"}),
        )]
    }

    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        *self.ran.lock().unwrap() += 1;
        ToolOutcome::ok("three options")
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    model: Arc<ScriptedModel>,
    lookup: Arc<Lookup>,
    runner: DaemonTurnRunner,
}

/// A model that thinks for 20 s, looks something up, then answers with what its lookup said.
fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let clock = Arc::new(ManualClock::new(NOW));
    let lookup = Arc::new(Lookup::default());
    let daemon = Arc::new(
        Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>)
            .with_extra_tools(lookup.clone()),
    );
    let model = Arc::new(ScriptedModel::new(Box::new(move |_, call| {
        Ok(if call == 0 {
            clock.advance(20_000);
            vec![
                ModelEvent::Block(ouro_core::ContentBlock::tool_use("l1", "lookup", json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            vec![
                ModelEvent::TextDelta("done".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        })
    })));
    let runner = DaemonTurnRunner::new(daemon, model.clone(), LaneName::Outward);
    Rig {
        _dir: dir,
        model,
        lookup,
        runner,
    }
}

fn dm(sense: &str, trust: Trust) -> SenseTurnRequest {
    SenseTurnRequest {
        session_id: format!("{sense}:{CHAT}"),
        text: "can you find us a table tonight?".into(),
        sender: BoundSender {
            transport: sense.into(),
            external_id: "+15550100001".into(),
            friend_id: None,
            display_name: Some("Sam Rivera".into()),
            friend_trust: trust,
            ceiling: trust,
            effective: trust,
        },
        attempt: 1,
        cancel: CancelToken::new(),
        media: Vec::new(),
        group: None,
        reply_to: Some(ReplyTo {
            sense: sense.into(),
            conversation_id: CHAT.into(),
            message_id: None,
        }),
    }
}

/// Runs `req` and says whether its lookup was held.
fn held(req: &SenseTurnRequest) -> bool {
    let rig = rig();
    assert_eq!(
        rig.runner.run(req, &mut |_| {}),
        TurnReply::Text("done".into())
    );
    let requests = rig.model.requests();
    let result = requests[1]
        .messages
        .last()
        .unwrap()
        .content
        .iter()
        .find_map(|b| match b {
            ouro_core::ContentBlock::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
        .unwrap();
    let was_held = result.starts_with("held:");
    assert_eq!(
        *rig.lookup.ran.lock().unwrap(),
        u32::from(!was_held),
        "{result}"
    );
    if was_held {
        assert!(result.contains("nothing from you for 20s"), "{result}");
        assert!(result.contains("`send_message`"), "{result}");
    }
    was_held
}

#[test]
fn a_dm_on_a_chat_holds_work_until_the_agent_speaks() {
    assert!(held(&dm("imessage", Trust::Family)));
    assert!(held(&dm("teams", Trust::Friend)));
    assert!(held(&dm("telegram", Trust::Family)));
}

#[test]
fn a_group_chat_is_not_held() {
    let mut req = dm("imessage", Trust::Family);
    req.group = Some(GroupChat {
        name: Some("dinner".into()),
        participants: Vec::new(),
    });
    assert!(!held(&req));
}

#[test]
fn a_turn_that_cannot_reach_its_conversation_mid_turn_is_not_held() {
    let mut req = dm("imessage", Trust::Family);
    req.reply_to = None;
    assert!(!held(&req));
}

#[test]
fn a_person_the_agent_may_not_message_is_not_held() {
    assert!(!held(&dm("imessage", Trust::Acquaintance)));
}

#[test]
fn a_sense_with_one_reply_per_turn_is_not_held() {
    assert!(!held(&dm("mail", Trust::Family)));
}
