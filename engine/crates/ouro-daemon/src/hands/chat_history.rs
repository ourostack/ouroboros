//! `chat_history`: the agent's one way to see this chat's stored history by item and take out an
//! item that keeps the conversation failing (a block a provider refuses every time). A removed
//! item stays in history, as it was, marked [`Message::removed`] with why, so history stays true
//! and the removal can be undone (`restore`); it is never sent to a provider again.
//!
//! Each turn gets its own: it reads the stored history as the turn loaded it, and its edits
//! reach the store with the turn's own CAS-guarded checkpoints and save ([`ChatHistory::apply`]),
//! so they never race the turn that made them.

use crate::outbound_record::TakenSends;
use crate::recent_exchange::{NOT_FOR_GUESTS, heard_by};
use ouro_core::redact::SecretRedactor;
use ouro_core::{ContentBlock, Effect, Message, Role, ToolCall, ToolContext, ToolDescriptor};
use ouro_core::{ToolExecutor, ToolOutcome, Trust, deed};
use ouro_mind::context::OUTPUT_LEFT;
use ouro_sense_host::runner::ReplyTo;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

pub const NAME: &str = "chat_history";
/// The number an agent gives for the first item. It isn't 0, because some models fill a number
/// they don't use with 0, and that would remove the first item.
pub(crate) const FIRST: usize = 1;
/// Items shown on each side of the one asked about.
const AROUND: usize = 2;
const PREVIEW_CHARS: usize = 160;

pub struct ChatHistory {
    /// The stored history as the turn loaded it; item [`FIRST`] is its index 0.
    stored: Vec<Message>,
    /// The same items as this turn may see them ([`heard_by`]).
    shown: Vec<Message>,
    guest: bool,
    /// Index in `stored` to its new mark: `Some(why)` removes it, `None` puts it back.
    edits: Mutex<BTreeMap<usize, Option<String>>>,
    redactor: Arc<SecretRedactor>,
}

impl ChatHistory {
    pub fn new(
        stored: Vec<Message>,
        redactor: Arc<SecretRedactor>,
        viewer: Trust,
        room: Option<&ReplyTo>,
    ) -> Self {
        let shown = heard_by(
            viewer,
            room,
            &stored,
            stored.len(),
            &TakenSends::of(&stored),
        )
        .into_owned();
        Self {
            stored,
            shown,
            guest: viewer.is_guest(),
            edits: Mutex::default(),
            redactor,
        }
    }

    fn edits(&self) -> std::sync::MutexGuard<'_, BTreeMap<usize, Option<String>>> {
        self.edits.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The turn's view before trimming, including the part no longer in the loop's history.
    pub(crate) fn shown(&self) -> &[Message] {
        &self.shown
    }

    /// Marks in `history`, the history about to be saved, each item this turn removed or put back.
    /// It no longer holds the first `dropped` stored items, and starts with `sends` kept of them.
    pub fn apply(&self, history: &mut [Message], dropped: usize, sends: usize) {
        let (sends, rest) = history.split_at_mut(sends);
        for (&item, mark) in self.edits().iter() {
            // Where it is now: results whose output left can look the same everywhere else.
            let (part, near) = match item.checked_sub(dropped) {
                Some(near) => (&mut *rest, near),
                None => (&mut *sends, 0),
            };
            if let Some(at) = locate(part, &self.stored[item], near) {
                part[at].removed = mark.clone();
            }
        }
    }

    /// `item` with this turn's edits.
    fn current(&self, item: usize) -> Option<String> {
        match self.edits().get(&item) {
            Some(mark) => mark.clone(),
            None => self.stored[item].removed.clone(),
        }
    }

    fn line(&self, item: usize) -> String {
        let m = &self.shown[item];
        let role = match m.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        // A turn above a guest may have written why.
        let theirs = self.guest && !self.edits().contains_key(&item);
        let removed = match self.current(item) {
            Some(_) if theirs => " [removed]".into(),
            Some(why) => format!(" [removed: {why}]"),
            None => String::new(),
        };
        format!("{} {role}{removed}: {}", item + FIRST, self.preview(m))
    }

    fn preview(&self, m: &Message) -> String {
        if m.removed.as_deref() == Some(crate::resume::REFUSED) {
            return "[refused turn]".into();
        }
        if m.removed.as_deref() == Some(NOT_FOR_GUESTS) {
            return format!("[{NOT_FOR_GUESTS}]");
        }
        let text = m
            .content
            .iter()
            .map(|b| match b {
                ContentBlock::Text { text, .. } => text.clone(),
                ContentBlock::ToolUse { name, input, .. } => {
                    format!("[call {name} {}]", deed(name, input))
                }
                ContentBlock::ToolResult { content, .. } => format!("[result {content}]"),
                ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } => {
                    "[thinking]".into()
                }
                ContentBlock::Media { mime_type, .. } => format!("[{mime_type}]"),
                ContentBlock::ToolReference { tool_name } => format!("[tool {tool_name}]"),
                ContentBlock::CompactionSummary { text, .. } => format!("[summary {text}]"),
                ContentBlock::Unknown(value) => format!("[unknown block {}]", value["type"]),
            })
            .collect::<Vec<_>>()
            .join(" ");
        let text = self
            .redactor
            .redact(&text.split_whitespace().collect::<Vec<_>>().join(" "));
        match text.char_indices().nth(PREVIEW_CHARS) {
            Some((cut, _)) => format!("{}\u{2026}", &text[..cut]),
            None if text.is_empty() => "(empty)".into(),
            None => text,
        }
    }

    /// The items around `item`, one per line.
    fn around(&self, item: usize) -> String {
        let last = self.stored.len() - 1;
        (item.saturating_sub(AROUND)..=(item + AROUND).min(last))
            .map(|i| self.line(i))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The index in `stored` of the item `key` names; 0 names none.
    fn item(&self, input: &Value, key: &str) -> Result<Option<usize>, String> {
        let Some(value) = input
            .get(key)
            .filter(|v| !v.is_null() && v.as_f64() != Some(0.0))
        else {
            return Ok(None);
        };
        let count = self.stored.len();
        let range = match count {
            0 => "it has no items".to_string(),
            n => format!("its items are {FIRST} to {n}"),
        };
        let index = value
            .as_u64()
            .and_then(|n| usize::try_from(n).ok()?.checked_sub(FIRST));
        match index {
            Some(n) if n < count => Ok(Some(n)),
            _ => Err(format!(
                "`{key}` {value} isn't an item of this chat's stored history: {range}. Nothing \
                 changed."
            )),
        }
    }

    fn run(&self, input: &Value) -> Result<String, String> {
        let remove = self.item(input, "remove")?;
        let restore = self.item(input, "restore")?;
        let around = self.item(input, "around")?;
        if remove
            .or(restore)
            .is_some_and(|i| self.stored[i].removed.as_deref() == Some(crate::resume::REFUSED))
        {
            return Err(
                "The model refused that turn. Its contents cannot be restored or resent.".into(),
            );
        }
        let why = input
            .get("why")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("removed by the agent");
        let said = match (remove, restore) {
            (Some(_), Some(_)) => return Err("Give `remove` or `restore`, not both.".into()),
            (Some(item), None) => {
                self.edits().insert(item, Some(why.to_string()));
                format!(
                    "Removed item {}. It stays in this chat's history, marked removed, and \
                     is no longer sent to the model, from this chat's next turn on. `restore` \
                     puts it back.\n",
                    item + FIRST
                )
            }
            (None, Some(item)) => {
                self.edits().insert(item, None);
                format!(
                    "Put item {} back: it is sent again from this chat's next turn on.\n",
                    item + FIRST
                )
            }
            (None, None) => String::new(),
        };
        let Some(at) = remove
            .or(restore)
            .or(around)
            .or(self.stored.len().checked_sub(1))
        else {
            return Ok("This chat has no stored history.".into());
        };
        Ok(format!(
            "{said}This chat's stored history has {} items. Around item {}:\n{}",
            self.stored.len(),
            at + FIRST,
            self.around(at)
        ))
    }
}

/// Which of a turn's items the saved history holds. Items are counted from the start of what was
/// stored before the turn, with the results a restart added in their place.
#[derive(Clone, Copy)]
pub struct OnDisk {
    /// How many of the first items a trim has taken out of it.
    pub dropped: usize,
    /// How many sends it starts with, kept of those.
    pub sends: usize,
    /// Where the items it holds end.
    pub end: usize,
    /// An item before `end` that no save holds yet.
    pub unsaved: Option<usize>,
}

impl OnDisk {
    /// Where the saved history holds `item`, if it does.
    pub fn place(&self, item: usize) -> Option<usize> {
        if item >= self.end || self.unsaved == Some(item) {
            return None;
        }
        let skipped = usize::from(self.unsaved.is_some_and(|unsaved| unsaved < item));
        (item + self.sends).checked_sub(self.dropped + skipped)
    }
}

/// Where `message` is in `history`: at `near` when it is there, or else the same message
/// nearest `near`. A removal mark doesn't count, nor does thinking, which requests leave out, nor
/// what a call returned once that has left the chat.
pub fn locate(history: &[Message], message: &Message, near: usize) -> Option<usize> {
    let left = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { content, .. } if content.starts_with(OUTPUT_LEFT));
    let same_block = |a: &ContentBlock, b: &ContentBlock| match (a, b) {
        (
            ContentBlock::ToolResult {
                tool_use_id: a_id,
                is_error: a_error,
                ..
            },
            ContentBlock::ToolResult {
                tool_use_id: b_id,
                is_error: b_error,
                ..
            },
        ) if left(a) || left(b) => (a_id, a_error) == (b_id, b_error),
        _ => a == b,
    };
    let said = |m: &Message| -> Vec<ContentBlock> {
        (m.content.iter().filter(|b| !b.is_thinking()).cloned()).collect()
    };
    let wanted = said(message);
    let same = |m: &Message| {
        let blocks = said(m);
        m.role == message.role
            && blocks.len() == wanted.len()
            && blocks.iter().zip(&wanted).all(|(a, b)| same_block(a, b))
    };
    if history.get(near).is_some_and(same) {
        return Some(near);
    }
    (0..history.len())
        .filter(|&i| same(&history[i]))
        .min_by_key(|&i| i.abs_diff(near))
}

impl ToolExecutor for ChatHistory {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                NAME,
                "This chat's stored history, by item number, counting from 1: shows the items around one, and removes an item that keeps the chat failing (such as one a provider refuses) or puts a removed one back. A removed item stays in history, marked removed, and is no longer sent to the model. With no arguments, shows the latest items.",
                json!({
                    "type": "object",
                    "properties": {
                        "around": {"type": "integer", "minimum": FIRST, "description": "Item to show, with the items next to it."},
                        "remove": {"type": "integer", "minimum": FIRST, "description": "Item to remove."},
                        "restore": {"type": "integer", "minimum": FIRST, "description": "Removed item to put back."},
                        "why": {"type": "string", "description": "Why the item is removed, kept with it."}
                    }
                }),
            )
            .with_effect(Effect::Write, false),
        ]
    }

    fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
        match self.run(&call.input) {
            Ok(text) => ToolOutcome::ok(text),
            Err(text) => ToolOutcome::error(text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(stored: Vec<Message>) -> ChatHistory {
        ChatHistory::new(stored, Arc::new(SecretRedactor::new()), Trust::Own, None)
    }

    #[test]
    fn a_sent_message_is_previewed_by_what_it_said() {
        let send = json!({"as_said": "Kit asked. ".repeat(20), "text": "Dinner is at 7."});
        let send = ContentBlock::tool_use("s", "send_message", send);
        let said = tool(vec![Message::assistant(vec![send])]).run(&json!({}));
        let said = said.unwrap();
        assert!(
            said.contains("Dinner is at 7.") && !said.contains("Kit"),
            "{said}"
        );
    }

    #[test]
    fn a_guest_is_shown_no_more_of_an_item_than_its_requests_carry() {
        let found = ContentBlock::tool_result("look", "FOUND", false);
        let mut stored = vec![Message::user_text("Apples?"), Message::user(vec![found])];
        stored.push(Message::user_text("Pears?"));
        stored[2].removed = Some("WHY".into());
        for (viewer, told) in [(Trust::Friend, false), (Trust::Own, true)] {
            let redactor = Arc::new(SecretRedactor::new());
            let tool = ChatHistory::new(stored.clone(), redactor, viewer, None);
            let said = tool.run(&json!({})).unwrap();
            assert!(
                said.contains("1 user: Apples?") && said.contains("2 user"),
                "{said}"
            );
            assert_eq!(said.contains("FOUND"), told, "{viewer:?}: {said}");
            assert_eq!(said.contains("[removed: WHY]"), told, "{viewer:?}: {said}");
        }
    }

    fn stored() -> Vec<Message> {
        vec![
            Message::user_text("hello"),
            Message::assistant_text("hi"),
            Message::user_text("the refused one"),
            Message::assistant_text("ok"),
        ]
    }

    #[test]
    fn a_refused_turn_cannot_be_previewed_relabelled_or_restored() {
        let mut private = Message::user_text("PRIVATE");
        private.removed = Some(crate::resume::REFUSED.into());
        let history = tool(vec![private]);
        assert!(
            !history
                .run(&json!({"around":1}))
                .unwrap()
                .contains("PRIVATE")
        );
        assert!(history.run(&json!({"remove":1, "why":"other"})).is_err());
        assert!(history.run(&json!({"restore":1})).is_err());
    }

    #[test]
    fn an_item_out_of_range_is_refused_and_nothing_changes() {
        let t = tool(stored());
        let err = t.run(&json!({"remove": 5})).unwrap_err();
        assert_eq!(
            err,
            "`remove` 5 isn't an item of this chat's stored history: its items are 1 to 4. \
             Nothing changed."
        );
        assert!(t.run(&json!({"around": -1})).is_err());
        assert!(
            tool(Vec::new())
                .run(&json!({"remove": 1}))
                .unwrap_err()
                .contains("it has no items")
        );
        assert_eq!(
            tool(Vec::new()).run(&json!({})).unwrap(),
            "This chat has no stored history."
        );
        let mut saved = stored();
        t.apply(&mut saved, 0, 0);
        assert_eq!(saved, stored());
    }

    #[test]
    fn a_removal_shows_what_it_removed_and_is_kept_with_the_item_until_restored() {
        let t = tool(stored());
        let said = t.run(&json!({"remove": 3, "why": "refused"})).unwrap();
        assert!(said.starts_with("Removed item 3."), "{said}");
        assert!(
            said.contains("3 user [removed: refused]: the refused one"),
            "{said}"
        );
        assert!(
            said.contains("1 user: hello") && said.contains("4 assistant: ok"),
            "{said}"
        );
        assert!(t.run(&json!({"remove": 2, "restore": 3})).is_err());

        // A trim since moved it: it is found as the same message.
        let mut saved = stored()[1..].to_vec();
        t.apply(&mut saved, 1, 0);
        assert_eq!(saved[1].removed.as_deref(), Some("refused"));
        assert_eq!(saved[1].text(), "the refused one");

        let said = t.run(&json!({"restore": 3})).unwrap();
        assert!(said.contains("3 user: the refused one"), "{said}");
        t.apply(&mut saved, 1, 0);
        assert_eq!(saved[1].removed, None);
        assert!(t.run(&json!({})).unwrap().contains("Around item 4:"));
    }

    #[test]
    fn an_unused_number_filled_with_0_changes_nothing_and_the_first_item_can_still_go() {
        let t = tool(stored());
        let shown = t.run(&json!({"around": 2})).unwrap();
        for filled in [
            json!({"around": 2, "remove": 0}),
            json!({"around": 2, "remove": 0, "restore": 0}),
        ] {
            assert_eq!(t.run(&filled).unwrap(), shown, "{filled}");
        }
        let mut saved = stored();
        t.apply(&mut saved, 0, 0);
        assert_eq!(saved, stored());

        let said = t.run(&json!({"around": 0, "remove": 1, "restore": 0}));
        assert!(said.unwrap().starts_with("Removed item 1."));
        t.apply(&mut saved, 0, 0);
        assert!(saved[0].removed.is_some());
        assert_eq!(saved[1..], stored()[1..]);
    }

    #[test]
    fn a_block_type_this_version_does_not_know_is_named_by_its_type() {
        let t = tool(vec![Message::user(vec![ContentBlock::Unknown(
            json!({"type": "later"}),
        )])]);
        let said = t.run(&json!({})).unwrap();
        assert!(said.contains("1 user: [unknown block \"later\"]"), "{said}");
    }

    /// With one id for every call, results whose output has left differ only in where they are.
    #[test]
    fn an_edit_marks_its_own_item_after_a_trim_moved_it() {
        let step = |said: &str| Message::user(vec![ContentBlock::tool_result("c", said, false)]);
        let tool = tool(["hay", "oats", "barn", "shed", "loft"].map(step).to_vec());
        for item in [1, 3] {
            tool.run(&json!({"remove": item})).unwrap();
        }
        let mut saved = vec![step(OUTPUT_LEFT); 4];
        tool.apply(&mut saved, 1, 0);
        let marked: Vec<_> = saved.iter().map(|m| m.removed.is_some()).collect();
        assert_eq!(marked, [false, true, false, false]);

        // Kept sends stand before the items that stayed, and an edit of one marks it there.
        let send = Message::assistant_text("Dinner is at 7.");
        let stored = [send.clone(), step("hay"), step("oats"), send.clone()];
        let tool = self::tool(stored.to_vec());
        for item in [1, 3] {
            tool.run(&json!({"remove": item})).unwrap();
        }
        let mut saved = vec![send.clone(), step(OUTPUT_LEFT), step(OUTPUT_LEFT), send];
        tool.apply(&mut saved, 1, 1);
        let marked: Vec<_> = saved.iter().map(|m| m.removed.is_some()).collect();
        assert_eq!(marked, [true, false, true, false]);
    }

    #[test]
    fn an_item_no_save_holds_has_no_place_and_the_ones_after_it_move_up() {
        let places = |disk: OnDisk| [0, 1, 2, 3, 4].map(|item| disk.place(item));
        let loaded = OnDisk {
            dropped: 0,
            sends: 0,
            end: 4,
            unsaved: Some(2),
        };
        assert_eq!(places(loaded), [Some(0), Some(1), None, Some(2), None]);
        let saved = OnDisk {
            dropped: 1,
            sends: 0,
            end: 5,
            unsaved: None,
        };
        assert_eq!(places(saved), [None, Some(0), Some(1), Some(2), Some(3)]);
        // A send it kept stands before the items that stayed.
        let kept = OnDisk {
            dropped: 3,
            sends: 1,
            ..saved
        };
        assert_eq!(places(kept), [None, None, Some(0), Some(1), Some(2)]);
    }

    /// A provider can use a call's id again, so only output that has left matches any other.
    #[test]
    fn a_result_is_found_by_its_output_until_that_leaves() {
        let result =
            |said: &str| Message::user(vec![ContentBlock::tool_result("call-1", said, false)]);
        let history = [result("barn"), result("shed")];
        assert_eq!(locate(&history, &result("shed"), 0), Some(1));
        assert_eq!(locate(&history, &result("loft"), 0), None);
        let history = [result("barn"), result(OUTPUT_LEFT)];
        assert_eq!(locate(&history, &result("shed"), 0), Some(1));
    }
}
