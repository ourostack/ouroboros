//! Living relationships through the bundle's `friends` MCP server (@ouro.bot/friends), when the
//! bundle configures one. Each sense turn is observed: the person's message before the turn, each
//! one the turn reads while it runs, and what the agent delivered after it. Before the agent speaks, friends' `perceive` adds the social
//! picture of the room to the turn's context: who's here and their local time, whose turn it is,
//! how the agent's last messages landed, the room's norms and the agent's impressions of each
//! person. friends writes no friend record, so none of this touches trust. Without a `friends`
//! server, nothing here runs.

use crate::{Delivered, RestDecision, TurnRequest};
use ouro_sense_host::host::Said;
use ouro_sense_host::runner::TurnReply;
use serde_json::{Value, json};

/// The `mcpServers` name the daemon looks for.
pub const FRIENDS_SERVER: &str = "friends";

/// The two habits a bundle that runs friends has unless it defines its own `habits/<id>.md`: a
/// quick pass once people have gone quiet after talking with the agent, and a daily deep pass
/// (dreaming). Each is `(file, title, rhythm key, rhythm, prompt)`; the agent tunes either rhythm
/// with `tune_habit`, which writes the habit out to its file first.
pub const HABITS: [(&str, &str, &str, &str, &str); 2] = [
    (
        "friends-reflect.md",
        "Reflect on conversations",
        "after_activity",
        "15m",
        "People have gone quiet after talking with you. Call `mcp__friends__reflect` with `depth: \"quick\"` and no room: it turns what was said in every room with new observations into impressions, on your cheap model. If it returns `needs_thought`, think the brief through and call it again with `proposals`. A pass reads only so much, oldest first: while the result's `unreflected` is above 0, call it again the same way, and stop if a pass fails or the number doesn't go down. Then end the turn quietly, with no message.",
    ),
    (
        "friends-dream.md",
        "Dream about the people you know",
        "cadence",
        "daily",
        "Dream: call `mcp__friends__reflect` with `depth: \"deep\"`. Your stronger model reads what no pass has read yet, merges duplicate impressions, fades what newer observations contradict, adds follow-ups, and lets faded impressions go. If it returns `needs_thought`, take your time with the brief and call it again with `proposals`. A pass reads only so much, oldest first: while the result's `unreflected` is above 0, call it again the same way, and stop if a pass fails or the number doesn't go down. Then end the turn quietly, with no message.",
    ),
];

/// The room a sense turn happened in: `<sense>:<conversation id>`. Sub-agent and control turns
/// have no room.
pub fn room_of(req: &TurnRequest) -> Option<String> {
    let reply = req.reply_to.as_ref()?;
    (!reply.conversation_id.trim().is_empty())
        .then(|| format!("{}:{}", reply.sense, reply.conversation_id))
}

/// Who spoke: the friend id when a record claims the sender, otherwise the name the sense gave.
fn speaker(req: &TurnRequest) -> Option<String> {
    [req.friend_id.as_deref(), req.sender_name.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

fn room_args(req: &TurnRequest, room: String, events: Vec<Value>) -> Value {
    let mut args = json!({
        "room": room,
        "roomKind": if req.group.is_some() { "group" } else { "direct" },
        "events": events,
    });
    if let Some(name) = req
        .group
        .as_ref()
        .and_then(|g| g.name.as_deref())
        .filter(|n| !n.trim().is_empty())
    {
        args["roomName"] = json!(name);
    }
    args
}

/// The message a turn starts with, for one whose host keeps no count of its messages.
pub fn opening(req: &TurnRequest) -> Said {
    let reply = req.reply_to.as_ref();
    Said {
        message_id: reply.and_then(|r| r.message_id.clone()),
        text: req.message.clone(),
    }
}

/// `observe` arguments for messages the turn's person sent, each under its own id: those the turn
/// starts with, or those it read while it ran.
pub fn inbound_observation(req: &TurnRequest, said: &[Said]) -> Option<Value> {
    let room = room_of(req)?;
    let from = speaker(req)?;
    let events: Vec<Value> = (said.iter())
        .map(|said| {
            let mut event = json!({ "type": "message", "from": from, "text": said.text });
            if let Some(id) = said.message_id.as_deref() {
                event["messageId"] = json!(id);
            }
            if req.group.is_none() {
                event["to"] = json!(["agent"]);
            }
            event
        })
        .collect();
    (!events.is_empty()).then(|| room_args(req, room, events))
}

/// `observe` arguments for how the agent answered in this turn's room: each `send_message` it
/// delivered there, or else its reply (the turn's own text, which the sense sends). A finished turn
/// that said nothing there is `rest`, the agent choosing to stay quiet, with the reason it gave the
/// `rest` tool; a tapback it confirmed sending is also a `reaction` on the message it answered. A turn that was stopped,
/// failed or is waiting for approval has not answered yet, so it is not observed.
pub fn outbound_observation(
    req: &TurnRequest,
    status: &str,
    text: &str,
    delivered: &[Delivered],
    rest: Option<&RestDecision>,
) -> Option<Value> {
    if !matches!(status, "completed" | "completed_truncated") {
        return None;
    }
    let room = room_of(req)?;
    let reply = req.reply_to.as_ref()?;
    let answering = |mut event: Value| {
        if let Some(id) = reply.message_id.as_deref() {
            event["replyTo"] = json!(id);
        }
        event
    };
    let mut events: Vec<Value> = delivered
        .iter()
        .filter(|d| d.is_to(&reply.sense, &reply.conversation_id))
        .map(|d| {
            let mut event = json!({ "type": "message", "from": "agent" });
            if let Some(id) = d.message_id.as_deref() {
                event["messageId"] = json!(id);
            }
            answering(event)
        })
        .collect();
    match TurnReply::from_text(text.to_string()) {
        TurnReply::Text(said) if events.is_empty() => {
            events.push(answering(
                json!({ "type": "message", "from": "agent", "text": said }),
            ));
        }
        _ if events.is_empty() => {
            let tapback = rest.and_then(|r| r.react.as_deref());
            if let (Some(reaction), Some(_)) = (tapback, reply.message_id.as_deref()) {
                events.push(answering(
                    json!({ "type": "reaction", "from": "agent", "reaction": reaction }),
                ));
            }
            let mut event = json!({ "type": "rest", "from": "agent" });
            if let Some(reason) = rest.map(|r| r.reason.trim()).filter(|r| !r.is_empty()) {
                event["text"] = json!(reason);
            }
            events.push(answering(event));
        }
        _ => {}
    }
    Some(room_args(req, room, events))
}

/// `perceive`'s picture, as the lines that go into the turn's context.
pub fn picture(result: &Value) -> Option<String> {
    let text = result.get("text").and_then(Value::as_str)?.trim();
    (!text.is_empty()).then(|| format!("social picture (friends, private to you):\n{text}"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use ouro_sense_host::identity::GroupChat;
    use ouro_sense_host::runner::ReplyTo;

    fn turn(group: bool) -> TurnRequest {
        let mut req = TurnRequest::new("s1", "can you look at this?");
        req.friend_id = Some("theo".into());
        req.sender_name = Some("Theo".into());
        req.reply_to = Some(ReplyTo {
            sense: "imessage".into(),
            conversation_id: "chat1".into(),
            message_id: Some("m1".into()),
        });
        if group {
            req.group = Some(GroupChat {
                name: Some("Book club".into()),
                participants: Vec::new(),
            });
        }
        req
    }

    #[test]
    fn a_group_message_is_observed_in_its_room() {
        let args = inbound_observation(&turn(true), &[opening(&turn(true))]).unwrap();
        assert_eq!(
            args,
            json!({
                "room": "imessage:chat1",
                "roomName": "Book club",
                "roomKind": "group",
                "events": [{ "type": "message", "from": "theo", "text": "can you look at this?", "messageId": "m1" }],
            })
        );
    }

    #[test]
    fn a_direct_message_is_to_the_agent_and_falls_back_to_the_sender_name() {
        let mut req = turn(false);
        req.friend_id = Some("  ".into());
        let args = inbound_observation(&req, &[opening(&req)]).unwrap();
        assert_eq!(args["roomKind"], "direct");
        assert_eq!(args["events"][0]["from"], "Theo");
        assert_eq!(args["events"][0]["to"], json!(["agent"]));
        assert!(args.get("roomName").is_none());
    }

    #[test]
    fn turns_without_a_room_or_speaker_are_not_observed() {
        let mut req = turn(true);
        req.reply_to = None;
        assert!(inbound_observation(&req, &[opening(&req)]).is_none());
        let mut req = turn(true);
        req.friend_id = None;
        req.sender_name = None;
        assert!(inbound_observation(&req, &[opening(&req)]).is_none());
    }

    fn sent(conversation: &str, id: Option<&str>) -> Delivered {
        Delivered {
            sense: "imessage".into(),
            conversation_id: conversation.into(),
            message_id: id.map(str::to_string),
        }
    }

    #[test]
    fn the_agents_reply_is_observed_as_its_message_in_the_room() {
        let args = outbound_observation(&turn(true), "completed", "on it", &[], None).unwrap();
        assert_eq!(
            args["events"],
            json!([{ "type": "message", "from": "agent", "text": "on it", "replyTo": "m1" }])
        );
    }

    #[test]
    fn messages_sent_to_the_room_count_and_messages_elsewhere_do_not() {
        let delivered = [sent("other", None), sent("chat1", Some("a1"))];
        let args = outbound_observation(&turn(true), "completed", "", &delivered, None).unwrap();
        assert_eq!(
            args["events"],
            json!([{ "type": "message", "from": "agent", "messageId": "a1", "replyTo": "m1" }])
        );
    }

    #[test]
    fn saying_nothing_in_the_room_is_rest() {
        for text in ["", "   ", ouro_core::SILENT_REPLY] {
            let args =
                outbound_observation(&turn(true), "completed", text, &[sent("other", None)], None)
                    .unwrap();
            assert_eq!(
                args["events"],
                json!([{ "type": "rest", "from": "agent", "replyTo": "m1" }])
            );
        }
    }

    fn rested(reason: &str, react: Option<&str>) -> RestDecision {
        RestDecision {
            reason: reason.into(),
            react: react.map(str::to_string),
            via_hook: false,
        }
    }

    #[test]
    fn rest_keeps_its_reason_and_a_tapback_is_a_reaction_to_the_message() {
        let quiet = rested("not addressed; Nina and Juno mid-thread", None);
        let args = outbound_observation(&turn(true), "completed", "", &[], Some(&quiet)).unwrap();
        assert_eq!(
            args["events"],
            json!([{ "type": "rest", "from": "agent", "text": "not addressed; Nina and Juno mid-thread", "replyTo": "m1" }])
        );

        let tapback = rested("  ", Some("heart"));
        let args = outbound_observation(&turn(true), "completed", "", &[], Some(&tapback)).unwrap();
        assert_eq!(
            args["events"],
            json!([
                { "type": "reaction", "from": "agent", "reaction": "heart", "replyTo": "m1" },
                { "type": "rest", "from": "agent", "replyTo": "m1" },
            ])
        );

        // Without the message's id there is nothing to react to, so only the rest is recorded.
        let mut req = turn(true);
        req.reply_to.as_mut().unwrap().message_id = None;
        let args = outbound_observation(&req, "completed", "", &[], Some(&tapback)).unwrap();
        assert_eq!(args["events"], json!([{ "type": "rest", "from": "agent" }]));
    }

    #[test]
    fn a_turn_that_has_not_answered_yet_is_not_observed() {
        for status in ["cancelled", "awaiting_approval", "timed_out", "loop_broken"] {
            assert!(
                outbound_observation(&turn(true), status, "on it", &[], None).is_none(),
                "{status}"
            );
        }
        let mut req = turn(true);
        req.reply_to = None;
        assert!(outbound_observation(&req, "completed", "on it", &[], None).is_none());
    }

    #[test]
    fn the_picture_is_perceives_text() {
        assert_eq!(
            picture(&json!({ "ok": true, "text": "Room: X (group, 2 people).\nAri (family), 4:02pm Sun, usually awake" })).unwrap(),
            "social picture (friends, private to you):\nRoom: X (group, 2 people).\nAri (family), 4:02pm Sun, usually awake"
        );
        assert!(picture(&json!({ "text": "  " })).is_none());
        assert!(picture(&json!({ "status": "not_found" })).is_none());
    }
}
