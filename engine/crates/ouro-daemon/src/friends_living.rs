//! Living relationships through the bundle's `friends` MCP server (@ouro.bot/friends), when the
//! bundle configures one. Each sense turn is observed: the person's message before the turn, then
//! each one the turn reads, and each one it delivered there once that step is saved, with when it
//! was sent, and how it answered, in the order the agent read and wrote them.
//!
//! A turn that goes on after a restart tells again what it had read and written there, in the same
//! order: each message it read is saved with when it first did. friends skips a message it has by
//! its id, so the order holds only for what it hadn't heard, and a turn that goes on after an
//! approval tells what it had written after the reply that let it go on. So from [`takes_read`] on,
//! each message and rest of the agent's lists the messages it had read that friends hasn't taken yet
//! ([`Unsettled`], which the journal keeps across a restart), and friends counts those alone as
//! answered, whatever the order. One told again after a restart or an approval lists what the turn
//! that wrote it had read by then, and a side turn's lists none. An older friends goes by the
//! order: when it had heard only some of a turn's messages before a restart, a message the turn
//! read late can count as answered, and one it had answered as still owed.
//!
//! friends before [`takes_late`] counts as owed only what was sent after the agent's last word. So
//! it is told of a message read after the agent wrote or rested there, though sent before, without
//! its time ([`LastWords`]).
//!
//! Before the agent speaks, friends' `perceive` adds the social picture of the room to the turn's
//! context: who's here and their local time, whose turn it is, how the agent's last messages
//! landed, the room's norms and the agent's impressions of each person. friends writes no friend
//! record, so none of this touches trust. Without a `friends` server, nothing here runs.

use crate::{Delivered, RestDecision, TurnRequest, format_utc_iso8601};
use ouro_arc::ArcStore;
use ouro_sense_host::host::Said;
use ouro_sense_host::runner::TurnReply;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

/// The `mcpServers` name the daemon looks for.
pub const FRIENDS_SERVER: &str = "friends";
/// The npm package it runs.
pub const FRIENDS_PACKAGE: &str = "@ouro.bot/friends";

/// Whether friends of this version works out what is owed, and what to reflect on, from the order
/// it was told, not from when each message was sent (ourostack/friends#1066). One of an unknown
/// version may not.
pub fn takes_late(version: Option<&semver::Version>) -> bool {
    is_from(version, "0.1.0-alpha.62")
}

/// Whether friends of this version takes, with the agent's message or rest, the list of what it
/// had read (ourostack/friends#1082).
pub fn takes_read(version: Option<&semver::Version>) -> bool {
    is_from(version, "0.1.0-alpha.66")
}

fn is_from(version: Option<&semver::Version>, first: &str) -> bool {
    let first = semver::Version::parse(first);
    version
        .zip(first.ok())
        .is_some_and(|(v, first)| *v >= first)
}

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
        message_id: reply
            .and_then(|r| r.message_id.clone())
            .or_else(|| req.inbound_key.clone()),
        text: req.message.clone(),
        at_ms: None,
    }
}

/// `observe`'s `at`: ISO, to the millisecond.
fn at(ms: u64) -> Value {
    let second = format_utc_iso8601(ms);
    json!(format!(
        "{}.{:03}Z",
        second.trim_end_matches('Z'),
        ms % 1000
    ))
}

/// When something was sent, unless a sense gave no time or one still to come: friends then goes by
/// when it hears of it.
fn sent_at(ms: Option<u64>, now_ms: u64) -> Option<Value> {
    ms.filter(|sent| (1..=now_ms).contains(sent)).map(at)
}

/// When the agent last wrote or rested in each room, as friends was told, in `observe`'s form.
#[derive(Debug, Default)]
pub struct LastWords(Mutex<HashMap<String, String>>);

impl LastWords {
    /// The agent's last word in `room`. For a room friends was told nothing of since this process
    /// started, `earlier` says when it was, and is asked once.
    pub fn in_room(&self, room: &str, earlier: impl FnOnce() -> Option<u64>) -> String {
        let mut rooms = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let earlier = || said_at(&earlier().map(at).unwrap_or_default()).to_string();
        rooms
            .entry(room.to_string())
            .or_insert_with(earlier)
            .clone()
    }

    /// Keeps the agent's words and rests in `args`, which friends was told by `now_ms`.
    pub fn note(&self, args: &Value, now_ms: u64) {
        let now = at(now_ms);
        let events = args["events"].as_array().into_iter().flatten();
        let own = events.filter(|e| e["from"] == "agent" && e["type"] != "reaction");
        let last = own.map(|e| said_at(e.get("at").unwrap_or(&now))).max();
        if let (Some(room), Some(last)) = (args["room"].as_str(), last) {
            let mut rooms = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            let known = rooms.entry(room.to_string()).or_default();
            if last > known.as_str() {
                *known = last.to_string();
            }
        }
    }
}

/// How far back friends can owe a message.
// 500: Ouro 12-28, since friends keeps a room's newest 500 events; documented as `ROOM_LOG_LIMIT`
// in ourostack/friends src/living/observe.ts.
pub const FRIENDS_KEEPS: usize = 500;

/// The messages friends was told of in each room, by id, that nothing it took from the agent since
/// says it has read. The journal keeps them, so a restart goes on from what friends really took.
/// The agent has read one once a turn that includes it, or is shown it as owed, saves its history:
/// a turn that fails before that leaves it unread.
#[derive(Debug, Default)]
pub struct Unsettled(Mutex<HashMap<String, Room>>);

#[derive(Debug, Default)]
struct Room {
    /// Each with whether the agent has read it.
    ids: Vec<(String, bool)>,
    /// Whether `ids` has what the journal kept from before.
    loaded: bool,
    /// Whether the journal has yet to keep `ids`.
    unsaved: bool,
}

impl Unsettled {
    /// Adds the people's messages in `args`, and returns those of `room` the agent has read. For a
    /// room the journal in `arc` keeps none for, as before it kept any, `earlier` gives those it
    /// read before.
    pub fn hear(
        &self,
        arc: Option<&ArcStore>,
        room: &str,
        args: &Value,
        earlier: impl FnOnce(&ArcStore) -> Option<Vec<String>>,
    ) -> Vec<String> {
        let mut rooms = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let known = rooms.entry(room.to_string()).or_default();
        if let Some(arc) = arc.filter(|_| !known.loaded) {
            // A journal that can't be read is asked again next time, and not written over.
            let before = match arc.friends_unsettled(room) {
                Ok(None) => earlier(arc).map(|ids| ids.into_iter().map(|id| (id, true)).collect()),
                kept => kept.ok().flatten(),
            };
            if let Some(before) = before {
                let since = std::mem::replace(&mut known.ids, before);
                since.iter().for_each(|(id, read)| known.add(id, *read));
                known.loaded = true;
                known.unsaved = true;
            }
        }
        let events = args["events"].as_array().into_iter().flatten();
        for id in events
            .filter(|e| e["from"] != "agent")
            .filter_map(|e| e["messageId"].as_str())
        {
            known.add(id, false);
        }
        let over = known.ids.len().saturating_sub(FRIENDS_KEEPS);
        known.ids.drain(..over);
        known.save(arc, room);
        let read = known.ids.iter().filter(|(_, read)| *read);
        read.map(|(id, _)| id.clone()).collect()
    }

    /// Notes that the agent has read `ids`, where they are left in `room`.
    pub fn mark_read(&self, arc: Option<&ArcStore>, room: &str, ids: &[String]) {
        let mut rooms = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(known) = rooms.get_mut(room) {
            let unread = known.ids.iter_mut().filter(|(_, read)| !read);
            for (_, read) in unread.filter(|(id, _)| ids.contains(id)) {
                *read = true;
                known.unsaved = true;
            }
            known.save(arc, room);
        }
    }

    /// Takes `read` off what is left in `room`.
    pub fn settle(&self, arc: Option<&ArcStore>, room: &str, read: &[String]) {
        let mut rooms = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(known) = rooms.get_mut(room) {
            let before = known.ids.len();
            known.ids.retain(|(id, _)| !read.contains(id));
            known.unsaved |= known.ids.len() != before;
            known.save(arc, room);
        }
    }
}

impl Room {
    fn add(&mut self, id: &str, read: bool) {
        match self.ids.iter_mut().find(|(known, _)| known == id) {
            Some((_, known)) => *known |= read,
            None => self.ids.push((id.to_string(), read)),
        }
        self.unsaved = true;
    }

    /// One the journal doesn't take is kept with the next change.
    fn save(&mut self, arc: Option<&ArcStore>, room: &str) {
        if let Some(arc) = arc.filter(|_| self.loaded && self.unsaved) {
            self.unsaved = arc.keep_friends_unsettled(room, &self.ids).is_err();
        }
    }
}

/// Lists in `args` what the agent had read when it wrote or rested: `told`, with the first of those
/// events that has no list of its own. A friends that takes no `lists` gets none. Returns what the
/// events settle.
pub fn list_read(args: &mut Value, told: Vec<String>, lists: bool) -> Vec<String> {
    let mut left = Some(told);
    let mut settled = Vec::new();
    let events = args["events"].as_array_mut().into_iter().flatten();
    for event in events.filter(|e| e["from"] == "agent" && e["type"] != "reaction") {
        let own = event["read"].as_array().map(|own| {
            let ids = own.iter().filter_map(Value::as_str);
            ids.map(str::to_string).collect()
        });
        let read: Vec<String> = own.unwrap_or_else(|| left.take().unwrap_or_default());
        if lists {
            event["read"] = json!(read);
        } else if let Some(event) = event.as_object_mut() {
            event.remove("read");
        }
        settled.extend(read);
    }
    settled
}

fn said_at(at: &Value) -> &str {
    at.as_str().unwrap_or_default()
}

/// `observe` arguments for messages the turn's person sent, each under its own id: those the turn
/// starts with, or those it read while it ran, in the order it read them. Each has the time it was
/// sent. When one was sent before the agent's `last_word` in the room, they go without: friends
/// before [`takes_late`] would take it for answered. Without a `last_word`, every one has its time.
pub fn inbound_observation(
    req: &TurnRequest,
    said: &[Said],
    last_word: Option<&str>,
    now_ms: u64,
) -> Option<Value> {
    let room = room_of(req)?;
    let from = speaker(req)?;
    let mut times = said.iter().filter_map(|said| sent_at(said.at_ms, now_ms));
    let in_order = last_word.is_none_or(|last| times.all(|sent| said_at(&sent) >= last));
    let events: Vec<Value> = (said.iter())
        .map(|said| {
            let mut event = json!({ "type": "message", "from": from, "text": said.text });
            if let Some(id) = said.message_id.as_deref() {
                event["messageId"] = json!(id);
            }
            if let Some(sent) = sent_at(said.at_ms, now_ms).filter(|_| in_order) {
                event["at"] = sent;
            }
            if req.group.is_none() {
                event["to"] = json!(["agent"]);
            }
            event
        })
        .collect();
    (!events.is_empty()).then(|| room_args(req, room, events))
}

/// What friends was told of a turn while it ran.
#[derive(Debug, Default)]
pub struct ToldSoFar {
    /// How many of the messages the turn wrote in its room.
    pub wrote: usize,
    /// Whether the turn may have read a message after the last of those.
    pub read_since: bool,
}

/// The messages in `delivered` that went to the room of `req`.
pub fn to_room<'a>(
    req: &'a TurnRequest,
    delivered: &'a [Delivered],
) -> impl Iterator<Item = &'a Delivered> {
    let reply = req.reply_to.as_ref();
    (delivered.iter()).filter(move |d| reply.is_some_and(|r| d.is_to(&r.sense, &r.conversation_id)))
}

/// One message the agent wrote, answering `reply_to`.
fn wrote(said: &Said, reply_to: Option<&str>, now_ms: u64) -> Value {
    let mut event = json!({ "type": "message", "from": "agent" });
    if !said.text.is_empty() {
        event["text"] = json!(said.text);
    }
    if let Some(delivered) = sent_at(said.at_ms, now_ms) {
        event["at"] = delivered;
    }
    if let Some(id) = &said.message_id {
        event["messageId"] = json!(id);
    }
    if let Some(id) = reply_to {
        event["replyTo"] = json!(id);
    }
    event
}

/// `observe` arguments for a message the turn just wrote in its room, answering `reply_to`, the
/// last message it had read. Without `read`, it had read all that friends was told of so far.
pub fn wrote_observation(
    req: &TurnRequest,
    said: &Said,
    reply_to: Option<&str>,
    read: Option<&[String]>,
    now_ms: u64,
) -> Option<Value> {
    let mut event = wrote(said, reply_to, now_ms);
    if let Some(read) = read {
        event["read"] = json!(read);
    }
    Some(room_args(req, room_of(req)?, vec![event]))
}

/// The messages in `delivered` that went to the turn's room and friends wasn't `told` of.
fn untold(req: &TurnRequest, delivered: &[Delivered], told: &ToldSoFar, now_ms: u64) -> Vec<Value> {
    let answering = req.reply_to.as_ref().and_then(|r| r.message_id.as_deref());
    (to_room(req, delivered).skip(told.wrote))
        .map(|d| wrote(&d.said(), answering, now_ms))
        .collect()
}

/// `observe` arguments for what a turn that was stopped, failed or waits for an approval had
/// `delivered` in its room, less what friends was `told` while it ran. It has not answered yet, so
/// nothing else about it is observed.
pub fn sent_observation(
    req: &TurnRequest,
    delivered: &[Delivered],
    told: &ToldSoFar,
    now_ms: u64,
) -> Option<Value> {
    let events = untold(req, delivered, told, now_ms);
    let room = room_of(req).filter(|_| !events.is_empty())?;
    Some(room_args(req, room, events))
}

/// `observe` arguments for how the agent answered in this turn's room, less what friends was `told`
/// while the turn ran: each `send_message` it delivered there, or else its reply (the turn's own
/// text, which the sense sends). A finished turn that said nothing there is `rest`, the agent
/// choosing to stay quiet, with the reason it gave the `rest` tool; a tapback it confirmed sending
/// is also a `reaction` on the message it went on. A turn that didn't
/// finish has no answer (see [`sent_observation`]).
pub fn outbound_observation(
    req: &TurnRequest,
    status: &str,
    text: &str,
    delivered: &[Delivered],
    rest: Option<&RestDecision>,
    told: &ToldSoFar,
    now_ms: u64,
) -> Option<Value> {
    if status != "completed" {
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
    let mut events = untold(req, delivered, told, now_ms);
    if events.is_empty() && told.wrote > 0 {
        // It answered already. What it read after that it either chose to leave, or still owes.
        let left = rest.is_some_and(|r| !r.via_hook && r.react.is_none());
        if !(told.read_since && left) {
            return None;
        }
    }
    match TurnReply::from_text(text.to_string()) {
        TurnReply::Text(said) if events.is_empty() && told.wrote == 0 => {
            events.push(answering(
                json!({ "type": "message", "from": "agent", "text": said }),
            ));
        }
        _ if events.is_empty() => {
            if let Some((reaction, on)) =
                rest.and_then(|r| r.react.as_ref().zip(r.react_to.as_ref()))
            {
                events.push(json!({ "type": "reaction", "from": "agent", "reaction": reaction, "replyTo": on }));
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

    #[test]
    fn what_was_read_goes_with_the_first_thing_written_and_stays_until_it_is_taken() {
        let people = |id: &str| json!({"events": [{"from": "sam", "messageId": id}]});
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let arc = Some(&store);
        let unsettled = Unsettled::default();
        let marks = |id: &str| unsettled.mark_read(arc, "sam", &[id.to_string()]);
        assert_eq!(
            unsettled.hear(None, "sam", &people("m1"), |_| None),
            [""; 0]
        );
        marks("m1");
        assert_eq!(unsettled.hear(None, "sam", &people("m1"), |_| None), ["m1"]);
        unsettled.hear(arc, "sam", &people("m1"), |_| Some(vec!["m0".into()]));
        let told = unsettled.hear(arc, "sam", &people("m2"), |_| panic!("asked twice"));
        assert_eq!(told, ["m0", "m1"], "m2 is still unread");
        marks("m2");
        let told = unsettled.hear(arc, "sam", &json!({}), |_| None);
        assert_eq!(told, ["m0", "m1", "m2"]);
        let restarted = Unsettled::default();
        let kept = restarted.hear(arc, "sam", &json!({}), |_| panic!("the journal has them"));
        assert_eq!(kept, told);
        let wrote = json!({"events": [
            {"type": "reaction", "from": "agent"},
            {"type": "message", "from": "agent"},
            {"type": "rest", "from": "agent"},
        ]});
        let mut args = wrote.clone();
        let read = list_read(&mut args, told.clone(), true);
        let lists = [0, 1, 2].map(|nth| args["events"][nth]["read"].clone());
        assert_eq!(lists, [json!(null), json!(["m0", "m1", "m2"]), json!([])]);
        assert_eq!(
            unsettled.hear(arc, "sam", &wrote, |_| None),
            told,
            "not taken"
        );
        unsettled.hear(arc, "sam", &people("m3"), |_| None);
        unsettled.settle(arc, "sam", &read);
        assert_eq!(unsettled.hear(arc, "sam", &wrote, |_| None), [""; 0]);
        let kept = store.friends_unsettled("sam").unwrap();
        assert_eq!(kept, Some(vec![("m3".to_string(), false)]));

        let mut args = json!({"events": [{"type": "rest", "from": "agent", "read": ["m1"]}]});
        assert_eq!(list_read(&mut args, told, false), ["m1"]);
        assert_eq!(args["events"][0]["read"], json!(null));
    }

    fn turn(group: bool) -> TurnRequest {
        let mut req = TurnRequest::new("s1", "can you look at this?");
        req.friend_id = Some("theo".into());
        req.sender_name = Some("Theo".into());
        req.reply_to = Some(ReplyTo {
            sense: "imessage".into(),
            conversation_id: "chat1".into(),
            message_id: Some("m1".into()),
            in_reply_to: None,
        });
        if group {
            req.group = Some(GroupChat {
                name: Some("Book club".into()),
                participants: Vec::new(),
            });
        }
        req
    }

    const NOW: u64 = 1_798_113_600_500;

    #[test]
    fn a_message_has_the_time_it_was_sent_unless_that_is_still_to_come() {
        for (at_ms, at) in [
            (Some(NOW - 60_000), json!("2026-12-24T11:59:00.500Z")),
            (Some(NOW + 1), Value::Null),
            (Some(0), Value::Null),
            (None, Value::Null),
        ] {
            let wrote = Delivered {
                at_ms,
                ..sent("chat1", Some("a1"))
            };
            let args = wrote_observation(&turn(true), &wrote.said(), None, None, NOW).unwrap();
            assert_eq!(args["events"][0]["at"], at);
            let said = Said {
                at_ms,
                ..opening(&turn(true))
            };
            let args = inbound_observation(&turn(true), &[said], None, NOW).unwrap();
            assert_eq!(args["events"][0]["at"], at);
        }
    }

    #[test]
    fn only_a_friends_known_to_take_late_messages_gets_their_times() {
        for (version, takes) in [
            (Some("0.1.0-alpha.61"), false),
            (Some("0.1.0-alpha.9"), false),
            (Some("0.1.0-alpha.62"), true),
            (Some("0.1.0-alpha.100"), true),
            (Some("0.1.0"), true),
            (None, false),
        ] {
            let version = version.map(|v| semver::Version::parse(v).unwrap());
            assert_eq!(takes_late(version.as_ref()), takes, "{version:?}");
        }
    }

    #[test]
    fn a_message_whose_sense_gives_no_id_goes_by_its_key() {
        let mut req = turn(true);
        req.inbound_key = Some("imessage:key-1".into());
        assert_eq!(opening(&req).message_id.as_deref(), Some("m1"));
        req.reply_to.as_mut().unwrap().message_id = None;
        assert_eq!(opening(&req).message_id.as_deref(), Some("imessage:key-1"));
    }

    #[test]
    fn a_blank_message_id_in_a_receipt_is_none() {
        let input = json!({ "sense": "teams", "conversation_id": "club", "text": "on it" });
        for (id, known) in [("", false), (" ", false), ("a1", true)] {
            let receipt = json!({ "delivered": true, "message_id": id });
            let sent = Delivered::from_receipt(&input, &receipt).unwrap();
            assert_eq!(sent.message_id.is_some(), known, "{id:?}");
        }
    }

    #[test]
    fn messages_sent_before_the_agents_last_word_go_without_their_times() {
        let told = LastWords::default();
        let room = "imessage:chat1";
        let ago = |ms: u64| Some(NOW - ms);
        let times = |last_word: &str, sent: [Option<u64>; 2]| {
            let said = sent.map(|at_ms| Said {
                at_ms,
                ..opening(&turn(true))
            });
            let args = inbound_observation(&turn(true), &said, Some(last_word), NOW).unwrap();
            [0, 1].map(|nth| args["events"][nth].get("at").is_some())
        };
        // Before this process: as the journal has it, asked once.
        assert_eq!(told.in_room(room, || None), "");
        let last = told.in_room(room, || ago(0));
        assert_eq!(times(&last, [ago(3), ago(1)]), [true, true]);

        let wrote = Said {
            at_ms: ago(2),
            ..opening(&turn(true))
        };
        let wrote = wrote_observation(&turn(true), &wrote, None, None, NOW).unwrap();
        told.note(&wrote, NOW);
        let last = told.in_room(room, || None);
        assert_eq!(times(&last, [ago(2), ago(1)]), [true, true]);
        assert_eq!(times(&last, [ago(3), ago(1)]), [false, false]);

        // A rest is a last word too, and has no time of its own; a reaction is none.
        let quiet = json!({ "room": room, "events": [{ "type": "reaction", "from": "agent" }] });
        told.note(&quiet, NOW);
        assert_eq!(told.in_room(room, || None), last);
        let rested = json!({ "room": room, "events": [{ "type": "rest", "from": "agent" }] });
        told.note(&rested, NOW);
        let last = told.in_room(room, || None);
        assert_eq!(times(&last, [ago(1), ago(0)]), [false, false]);
        assert_eq!(told.in_room("imessage:other", || None), "");
    }

    #[test]
    fn a_turn_that_did_not_finish_has_only_what_it_delivered_and_friends_was_not_told() {
        let sends = [sent("chat1", Some("a1")), sent("chat1", Some("a2"))];
        let count = |delivered: &[Delivered], wrote| {
            let told = ToldSoFar {
                wrote,
                read_since: true,
            };
            sent_observation(&turn(true), delivered, &told, NOW)
                .map(|args| args["events"].as_array().unwrap().len())
        };
        assert_eq!(count(&sends, 0), Some(2));
        assert_eq!(count(&sends, 1), Some(1));
        assert_eq!(count(&sends, 2), None);
        assert_eq!(count(&[sent("other", None)], 0), None);
    }

    #[test]
    fn a_group_message_is_observed_in_its_room() {
        let args = inbound_observation(&turn(true), &[opening(&turn(true))], None, NOW).unwrap();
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
        let args = inbound_observation(&req, &[opening(&req)], None, NOW).unwrap();
        assert_eq!(args["roomKind"], "direct");
        assert_eq!(args["events"][0]["from"], "Theo");
        assert_eq!(args["events"][0]["to"], json!(["agent"]));
        assert!(args.get("roomName").is_none());
    }

    #[test]
    fn turns_without_a_room_or_speaker_are_not_observed() {
        let mut req = turn(true);
        req.reply_to = None;
        assert!(inbound_observation(&req, &[opening(&req)], None, NOW).is_none());
        let mut req = turn(true);
        req.friend_id = None;
        req.sender_name = None;
        assert!(inbound_observation(&req, &[opening(&req)], None, NOW).is_none());
    }

    fn sent(conversation: &str, id: Option<&str>) -> Delivered {
        Delivered {
            sense: "imessage".into(),
            conversation_id: conversation.into(),
            message_id: id.map(str::to_string),
            text: "on it".into(),
            at_ms: Some(1_798_113_600_123),
        }
    }

    #[test]
    fn the_agents_reply_is_observed_as_its_message_in_the_room() {
        let args = outbound_observation(
            &turn(true),
            "completed",
            "on it",
            &[],
            None,
            &ToldSoFar::default(),
            NOW,
        )
        .unwrap();
        assert_eq!(
            args["events"],
            json!([{ "type": "message", "from": "agent", "text": "on it", "replyTo": "m1" }])
        );
    }

    #[test]
    fn messages_sent_to_the_room_count_and_messages_elsewhere_do_not() {
        let delivered = [sent("other", None), sent("chat1", Some("a1"))];
        let args = outbound_observation(
            &turn(true),
            "completed",
            "",
            &delivered,
            None,
            &ToldSoFar::default(),
            NOW,
        )
        .unwrap();
        assert_eq!(
            args["events"],
            json!([{ "type": "message", "from": "agent", "messageId": "a1", "replyTo": "m1",
                "text": "on it", "at": "2026-12-24T12:00:00.123Z" }])
        );
    }

    #[test]
    fn saying_nothing_in_the_room_is_rest() {
        for text in ["", "   ", ouro_core::SILENT_REPLY] {
            let args = outbound_observation(
                &turn(true),
                "completed",
                text,
                &[sent("other", None)],
                None,
                &ToldSoFar::default(),
                NOW,
            )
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
            react_to: react.map(|_| "m2".to_string()),
            via_hook: false,
        }
    }

    #[test]
    fn rest_keeps_its_reason_and_a_tapback_is_a_reaction_to_the_message() {
        let quiet = rested("not addressed; Nina and Juno mid-thread", None);
        let args = outbound_observation(
            &turn(true),
            "completed",
            "",
            &[],
            Some(&quiet),
            &ToldSoFar::default(),
            NOW,
        )
        .unwrap();
        assert_eq!(
            args["events"],
            json!([{ "type": "rest", "from": "agent", "text": "not addressed; Nina and Juno mid-thread", "replyTo": "m1" }])
        );

        let tapback = rested("  ", Some("heart"));
        let args = outbound_observation(
            &turn(true),
            "completed",
            "",
            &[],
            Some(&tapback),
            &ToldSoFar::default(),
            NOW,
        )
        .unwrap();
        assert_eq!(
            args["events"],
            json!([
                { "type": "reaction", "from": "agent", "reaction": "heart", "replyTo": "m2" },
                { "type": "rest", "from": "agent", "replyTo": "m1" },
            ])
        );
    }

    #[test]
    fn what_was_told_while_the_turn_ran_is_not_told_again() {
        let quiet = rested("nothing to add", None);
        let sends = [sent("chat1", Some("a1")), sent("chat1", Some("a2"))];
        let events = |wrote, read_since, rest| {
            let told = ToldSoFar { wrote, read_since };
            outbound_observation(&turn(true), "completed", "", &sends, rest, &told, NOW)
                .map(|args| args["events"].clone())
        };
        assert_eq!(
            events(1, true, None),
            Some(
                json!([{ "type": "message", "from": "agent", "messageId": "a2", "replyTo": "m1",
                    "text": "on it", "at": "2026-12-24T12:00:00.123Z" }])
            )
        );
        assert_eq!(events(2, false, Some(&quiet)), None);
        assert_eq!(
            events(2, true, None),
            None,
            "what it read since is still owed"
        );
        assert_eq!(
            events(2, true, Some(&quiet)),
            Some(
                json!([{ "type": "rest", "from": "agent", "text": "nothing to add", "replyTo": "m1" }])
            )
        );
    }

    #[test]
    fn a_turn_that_has_not_answered_yet_is_not_observed() {
        for status in ["cancelled", "awaiting_approval", "timed_out", "loop_broken"] {
            assert!(
                outbound_observation(
                    &turn(true),
                    status,
                    "on it",
                    &[],
                    None,
                    &ToldSoFar::default(),
                    NOW
                )
                .is_none(),
                "{status}"
            );
        }
        let mut req = turn(true);
        req.reply_to = None;
        assert!(
            outbound_observation(
                &req,
                "completed",
                "on it",
                &[],
                None,
                &ToldSoFar::default(),
                NOW
            )
            .is_none()
        );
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
