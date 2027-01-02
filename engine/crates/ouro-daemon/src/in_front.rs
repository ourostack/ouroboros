//! Whether all that was said in a chat since a request for a yes is in front of whoever decides on
//! that yes. Words go missing in many ways: a model refuses them, a turn fails on them, they come
//! in another thread, a long chat is trimmed. So this looks for each message, whole, in what the
//! decision is made from, and whatever isn't there counts as unread.

use crate::one_chat::same_chat;
use crate::{MAX_REQUEST_IMAGE_BYTES, neutralize_turn_context_tags, resume};
use ouro_arc::{ALONE, ArcStore};
use ouro_core::{ContentBlock, Message, Role};
use ouro_mind::context::{SESSION_MEDIA_SCHEME, session_media_path};
use ouro_mind::prompt::turn_context_of;
use ouro_sense_host::host::{bears_on_a_yes, session_of_message};
use ouro_sense_host::transcribe::VOICE_NOTE_PREFIX;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;

/// A message of the chat.
#[derive(Debug, Deserialize)]
pub(crate) struct Said {
    pub(crate) key: String,
    payload: Value,
    /// Whether a model refused it.
    pub(crate) refused: bool,
    /// Whether it has no answer, or one to only its start.
    pub(crate) unanswered: bool,
    /// Whether it came before the request, whose turn then may have read it.
    pub(crate) before: bool,
    /// Whether it arrived before the request, even if it was read again since.
    pub(crate) early: bool,
    /// Whether it answered a request of the chat's own, which is on record.
    decided: bool,
    /// Whether another person wrote it than who asked.
    somebody_else: bool,
}

/// What was written in any thread of the chat that `session` belongs to since `at_ms`, or read
/// there only since, or is still to be read, oldest first. The message `asked_by` is left out.
pub(crate) fn said_since(
    arc: &ArcStore,
    session: &str,
    at_ms: u64,
    asked_by: &str,
) -> ouro_arc::Result<Vec<Said>> {
    let since = format!(
        "SELECT json_group_array(json_object('key', key, 'payload', json(payload),
           'refused', json(iif(refused, 'true', 'false')),
           'unanswered', json(iif(unanswered, 'true', 'false')),
           'before', json(iif(since OR refused, 'false', 'true')),
           'early', json(iif(early AND NOT refused, 'true', 'false')),
           'decided', json(iif(decided, 'true', 'false')),
           'somebody_else', json(iif(somebody_else, 'true', 'false')))) FROM (
         SELECT i.idempotency_key AS key, i.payload, f.at IS NOT NULL AS refused,
           (max(i.received_at_ms, coalesce(t.last_started_ms, 0)), i.seq) > (CAST(?1 AS INTEGER),
             coalesce((SELECT seq FROM inbound_journal WHERE idempotency_key = ?2), 0)) AS since,
           i.received_at_ms < CAST(?1 AS INTEGER) AS early,
           t.status IS NOT 'completed' OR t.last_error IS NOT NULL AND (NOT {} OR EXISTS
             (SELECT 1 FROM control_flags WHERE value = 1
              AND name = 'unshown:' || i.idempotency_key || char(10) || i.idempotency_key))
             AS unanswered,
           EXISTS (SELECT 1 FROM side_effect_payloads
             WHERE idempotency_key = 'decisions:turn:' || i.idempotency_key) AS decided,
           json_extract(i.payload, '$.params.sender_external_id') <> (SELECT
             json_extract(payload, '$.params.sender_external_id') FROM inbound_journal
             WHERE idempotency_key = ?2) AS somebody_else
         FROM inbound_journal i LEFT JOIN turn_attempts t ON t.inbound_key = i.idempotency_key
         LEFT JOIN (SELECT substr(name, instr(name, ':') + 1) AS key, max(changed_at_ms) AS at
           FROM control_flags WHERE value = 1
           AND (name LIKE 'turn-refused:%' OR name LIKE 'peer-refused:%') GROUP BY 1) f
           ON f.key = i.idempotency_key
         WHERE (since OR f.at >= CAST(?1 AS INTEGER) OR t.status = 'pending'
               AND i.seq > (SELECT seq FROM inbound_journal WHERE idempotency_key = ?2))
           AND i.idempotency_key NOT IN (?2, ?2 || ?3)
           AND NOT EXISTS (SELECT 1 FROM inbound_journal alone
             WHERE alone.idempotency_key = i.idempotency_key || ?3)
         ORDER BY i.seq)",
        ouro_arc::answered_sql("i.idempotency_key")
    );
    let said = arc.find_payload(&since, &[&at_ms.to_string(), asked_by, ALONE])?;
    let mut said: Vec<Said> = said.map_or(Ok(Vec::new()), serde_json::from_value)?;
    said.retain(|said| said.is_in_chat_of(session));
    Ok(said)
}

impl Said {
    pub(crate) fn is_from_a_sense(&self) -> bool {
        !self.payload["sense_id"].is_null()
    }

    fn is_in_chat_of(&self, session: &str) -> bool {
        if !self.is_from_a_sense() {
            return self.payload["session"] == session;
        }
        let p = &self.payload["params"];
        let part = |name: &str| p[name].as_str().unwrap_or_default();
        let chat = format!("{}:{}", part("transport"), part("conversation_id"));
        let is_of = |chat: String| {
            (session.strip_prefix(&chat))
                .is_some_and(|thread| matches!(thread.chars().next(), None | Some('#')))
        };
        same_chat(&chat).is_some_and(is_of) || is_of(chat)
    }

    /// Whether only the chat's sense can show it to a turn of `session`, which has all else that
    /// was answered there.
    pub(crate) fn is_new_to(&self, session: &str) -> bool {
        let here = !self.is_from_a_sense()
            || session_of_message(&self.payload).is_none_or(|s| s == session);
        !self.refused && self.bears() && (self.unanswered || !here)
    }

    fn bears(&self) -> bool {
        !self.is_from_a_sense()
            || !self.decided && bears_on_a_yes(&self.key, &self.payload, self.somebody_else)
    }

    pub(crate) fn words(&self) -> String {
        if !self.is_from_a_sense() {
            return self.payload["message"].as_str().unwrap_or_default().into();
        }
        let blocks = self.payload["params"]["content_blocks"].as_array();
        let words = blocks.into_iter().flatten();
        let denied = |b: &Value| (b["decision"] == "denied").then_some("deny");
        let words: Vec<_> = words
            .filter_map(|b| b["text"].as_str().or(denied(b)))
            .collect();
        words.join("\n")
    }

    fn files(&self) -> &[Value] {
        let files = match self.is_from_a_sense() {
            true => &self.payload["params"]["attachments"],
            false => &self.payload["media"],
        };
        files.as_array().map_or(&[], Vec::as_slice)
    }

    fn lost_files(&self) -> &[Value] {
        let lost = &self.payload["params"]["transport_meta"]["attachment_errors"];
        lost.as_array().map_or(&[], Vec::as_slice)
    }
}

/// What one message of the history shows.
struct Shown<'a> {
    turn: Option<&'a str>,
    lines: Vec<String>,
    pictures: Vec<&'a str>,
}

/// The lines of `text` that say something, as they are compared. What a later turn quotes of a
/// message it makes up for is marked `>`.
fn lines(text: &str) -> impl Iterator<Item = String> + '_ {
    let lines = text.lines().map(str::trim);
    let lines = lines.map(|line| line.strip_prefix("> ").unwrap_or(line).trim());
    lines.filter(|line| !line.is_empty()).map(String::from)
}

impl<'a> Shown<'a> {
    fn of(turn: Option<&'a str>, content: &'a [ContentBlock], sent: &HashSet<&str>) -> Self {
        let mut shown = Self {
            turn,
            lines: Vec::new(),
            pictures: Vec::new(),
        };
        for block in content {
            match block {
                ContentBlock::Text { text, .. } => {
                    shown.lines.extend(lines(text));
                    // Keeps what two people said from being read as one message.
                    shown.lines.push(String::new());
                }
                ContentBlock::Media {
                    handle, alt_text, ..
                } if sent.contains(&**handle) => {
                    shown.pictures.push(alt_text.as_ref().unwrap_or(handle));
                }
                _ => {}
            }
        }
        shown
    }

    /// Takes out `words`, so that nothing else said is found in them.
    fn take(&mut self, words: &[String]) -> bool {
        let at = self.lines.windows(words.len()).position(|w| w == words);
        let Some(at) = at else { return false };
        self.lines[at..at + words.len()].fill(String::new());
        true
    }

    /// The lines about the file `handle`, up to those about the next one.
    fn about(&self, handle: &str) -> Option<&[String]> {
        let line = format!("[attachment {handle} ");
        let at = self.lines.iter().position(|l| l.starts_with(&line))?;
        let rest = &self.lines[at..];
        let next =
            (rest.iter().skip(1)).position(|l| l.starts_with("[attachment ") || l.is_empty());
        Some(&rest[..next.map_or(rest.len(), |n| n + 1)])
    }

    /// Whether everything in the `file` of the message `key` is here: a picture, or the words of a
    /// voice note. Of any other file, and of one that moves, there is a part at most, and no call
    /// that opened it says how much of it was read.
    fn has_all_of(&self, key: &str, file: &Value) -> bool {
        let named = |field: &str| file[field].as_str().unwrap_or_default();
        let (handle, mime) = (
            named("handle"),
            format!("{}{}", named("mime"), named("mime_type")),
        );
        let about = self.about(handle);
        let notes = about.unwrap_or_default();
        match mime.split_once('/') {
            Some(("audio", _)) => notes.iter().any(|l| l.starts_with(VOICE_NOTE_PREFIX)),
            Some(("image", "jpeg" | "jpg" | "png" | "webp" | "heic" | "heif")) => {
                let made = notes
                    .iter()
                    .find_map(|l| l.strip_prefix("[attached below: ")?.strip_suffix(']'));
                let unseen =
                    |l: &String| l.contains(" could not be used: ") || l.starts_with("[image: ");
                let is_it = |p: &&str| match made {
                    Some(made) => **p == *made,
                    None => [handle, named("name")].contains(p),
                };
                (about.is_some() || self.turn == Some(key))
                    && !notes.iter().any(unseen)
                    && self.pictures.iter().any(is_it)
            }
            _ => false,
        }
    }

    /// Whether the turn was told here that the message `said` brought files.
    fn tells_of_files(&self, said: &Said) -> bool {
        let handle = |file: &Value| {
            file["handle"]
                .as_str()
                .is_some_and(|h| self.about(h).is_some())
        };
        let lost = |file: &Value| {
            let line = format!(
                "[attachment \"{}\" ",
                file["name"].as_str().unwrap_or("unknown")
            );
            self.lines.iter().any(|l| l.starts_with(&line))
        };
        self.turn == Some(&*said.key)
            || said.files().iter().all(handle) && said.lost_files().iter().all(lost)
    }
}

/// The handles of the images that a request of `history` and `queued` has room for. The oldest give
/// way first, and never one that this leaves in.
fn images_sent<'a>(
    history: &'a [Message],
    queued: &'a [ContentBlock],
    root: Option<&Path>,
) -> HashSet<&'a str> {
    let Some(root) = root else {
        return HashSet::new();
    };
    let size = |handle: &str| match handle.strip_prefix(SESSION_MEDIA_SCHEME) {
        Some(digest) => std::fs::metadata(session_media_path(root, digest))
            .map_or(usize::MAX, |file| {
                (file.len() as usize).div_ceil(3) * 4 + 64
            }),
        None => handle.len(),
    };
    let queued = queued.iter().filter_map(|b| match b {
        ContentBlock::Media { handle, .. } => Some(&**handle),
        _ => None,
    });
    let images = history.iter().flat_map(Message::media_handles);
    let images: Vec<_> = images.chain(queued).collect();
    // The executor leaves out as much as half of its limit more than it has to.
    let mut room = MAX_REQUEST_IMAGE_BYTES / 2;
    let fits = |handle: &&&str| match room.checked_sub(size(handle)) {
        Some(left) => {
            room = left;
            true
        }
        None => false,
    };
    images.iter().rev().take_while(fits).copied().collect()
}

/// The part of `history` that the turn `key` wrote or read. A request can be brought behind what
/// came after it.
pub(crate) fn of_turn(history: &[Message], key: &str) -> Vec<Message> {
    let mut of = None;
    let its = history.iter().filter(|m| {
        of = resume::turn_key(m).or(of);
        of == Some(key)
    });
    its.cloned().collect()
}

/// Whether all of `since` is in `history`, or `queued` for the turn that reads it, as `clean` has
/// people's words. `root` is the agent's bundle, or nothing when the provider takes no pictures.
/// `answer` is the message that said yes. What came after the request can only be held by what
/// stands there behind the turn `told` of it, or from the first of it on.
pub(crate) fn holds_all(
    since: &[Said],
    answer: Option<&str>,
    (history, told): (&[Message], Option<&str>),
    queued: &[ContentBlock],
    root: Option<&Path>,
    clean: impl Fn(&str) -> String,
) -> bool {
    let after = since.iter().filter(|said| !said.before);
    let keys: HashSet<&str> = after.map(|said| &*said.key).collect();
    let theirs = |m: &Message| resume::turn_key(m).is_some_and(|key| keys.contains(key));
    let told = told.and_then(|told| {
        history
            .iter()
            .position(|m| resume::turn_key(m) == Some(told))
    });
    let first = told.or_else(|| history.iter().position(theirs));
    let first = first.unwrap_or(history.len());
    let mut shown = Vec::new();
    let images = images_sent(history, queued, root);
    let sent = |(_, m): &(usize, &Message)| m.removed.is_none();
    let mut behind = 0;
    for (at, m) in history.iter().enumerate().filter(sent) {
        behind += usize::from(at < first);
        // Only what the harness wrote above a message is in its context.
        let context = usize::from(turn_context_of(m).is_some());
        let mut of = Shown::of(resume::turn_key(m), &m.content[context..], &images);
        if m.role != Role::User {
            of.lines.clear();
            of.pictures.clear();
        }
        shown.push(of);
    }
    shown.push(Shown::of(None, queued, &images));

    let answer = answer.and_then(|key| since.iter().find(|said| said.key == key));
    let again = |said: &Said| {
        answer.is_some_and(|yes| {
            said.key == yes.key || said.words() == yes.words() && said.files().is_empty()
        })
    };
    let mut wanted: Vec<_> = (since.iter().filter(|said| said.bears() && !again(said)))
        .map(|said| (said, lines(&said.words()).collect::<Vec<_>>()))
        .collect();
    let files = |(said, _): &(&Said, _)| {
        // unseen: only where to look from, nothing is left out
        let (all, since) = (&shown[..], &shown[behind..]);
        if said.before {
            // The request came after it, from a turn that could open it.
            return all.iter().any(|m| m.tells_of_files(said));
        }
        let shows = |file: &Value| since.iter().any(|m| m.has_all_of(&said.key, file));
        said.lost_files().is_empty() && said.files().iter().all(shows)
    };
    if !wanted.iter().all(files) {
        return false;
    }
    // The longest first: a lone "no" is also the last line of somebody else's message.
    wanted.sort_by_key(|(_, words)| std::cmp::Reverse(words.len()));
    wanted.iter().all(|(said, words)| {
        words.is_empty() || {
            let cleaned: Vec<_> = lines(&clean(&said.words())).collect();
            let from = if said.before { 0 } else { behind };
            // unseen: only where to look from, nothing is left out
            shown[from..]
                .iter_mut()
                .any(|m| m.take(&cleaned) || m.take(words))
        }
    })
}

/// [`holds_all`]'s `clean` for a daemon that hides its secrets with `redact`.
pub(crate) fn as_shown(redact: impl Fn(&str) -> String) -> impl Fn(&str) -> String {
    move |words| neutralize_turn_context_tags(&redact(words)).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// What `words` and `meta` of somebody in the chat ask of the turn that decides.
    fn said(key: &str, words: &str, files: Value, meta: Value) -> Said {
        let params = json!({"transport": "chat", "conversation_id": "room",
            "sender_external_id": "robin", "idempotency_key": key, "sent_at": 1,
            "content_blocks": [{"kind": "text", "text": words}], "attachments": files,
            "transport_meta": meta});
        Said {
            key: key.into(),
            payload: json!({"sense_id": "chat", "params": params}),
            refused: false,
            unanswered: false,
            before: false,
            early: false,
            decided: false,
            somebody_else: false,
        }
    }

    fn talk(key: &str, words: &str) -> Said {
        said(key, words, json!([]), json!({}))
    }

    fn opening(key: &str, blocks: Vec<ContentBlock>) -> Message {
        resume::mark(Message::user(blocks), key)
    }

    fn holds(since: &[Said], history: &[Message]) -> bool {
        let root = Path::new("/nowhere");
        holds_all(
            since,
            None,
            (history, None),
            &[],
            Some(root),
            |words: &str| words.to_string(),
        )
    }

    #[test]
    fn a_message_counts_only_where_it_stands_by_itself() {
        let says = |key: &str, words: &str| opening(key, vec![ContentBlock::text(words)]);
        let long = "one thing\nno";
        let both = [talk("a", "no"), talk("b", long)];
        assert!(!holds(&both, &[says("b", long)]));
        assert!(holds(&both, &[says("a", "[Robin]\nno"), says("b", long)]));
        // The same words from before the request say nothing of it.
        let before = [says("old", "no"), says("b", long)];
        assert!(!holds(&both, &before));
        // Unless it came then, and joined the turn that asked.
        let mut joined = talk("a", "no");
        joined.before = true;
        assert!(holds(&[joined, talk("b", long)], &before));
        // What the agent said doesn't count.
        let quoted = Message::assistant(vec![ContentBlock::text("no")]);
        assert!(!holds(&both, &[says("b", long), quoted]));
        let mut refused = says("a", "no");
        refused.removed = Some(resume::REFUSED.into());
        assert!(!holds(&both, &[refused, says("b", long)]));
    }

    #[test]
    fn a_chat_has_what_was_said_under_either_of_its_names() {
        let mut limit = talk("k1", "Nothing over $100.");
        limit.payload["sense_id"] = json!("imessage");
        limit.payload["params"]["transport"] = json!("imessage");
        limit.payload["params"]["conversation_id"] = json!("any;-;+15550100");
        for (session, its) in [
            ("imessage:any;-;+15550100", true),
            ("imessage:iMessage;-;+15550100", true),
            ("imessage:iMessage;-;+15550199", false),
        ] {
            assert_eq!(limit.is_in_chat_of(session), its, "{session}");
        }
    }

    #[test]
    fn what_the_host_settles_itself_needs_nobody_to_read_it() {
        let reaction = {
            let mut reaction = talk("r", "");
            reaction.payload["params"]["content_blocks"] = json!([{"kind": "reaction",
                "target_external_id": "m", "name": "x"}]);
            reaction
        };
        assert!(holds(&[talk("n", "no 1234"), reaction], &[]));
        for words in ["1234", "no", "stop it if it rains"] {
            assert!(!holds(&[talk("n", words)], &[]), "{words}");
        }
    }

    #[test]
    fn a_file_counts_only_when_all_of_it_is_in_front() {
        let named = |name: &str, mime: &str| json!([{"handle": "attachment:chat:1", "mime": mime, "bytes": 3, "name": name}]);
        let note = |name: &str, mime: &str, more: &str| {
            format!("[attachment attachment:chat:1 \"{name}\" {mime} 3 bytes at /kept/1]{more}")
        };
        let heard = format!("\n{VOICE_NOTE_PREFIX}four");
        let made = "\n[attached below: a.heic as JPEG]";
        let failed = "\n[image: no picture of it, gone]";
        let sheet = "\n[attached below: a contact sheet]";
        let sound = "\nvideo's sound (machine transcript; may mishear words): four";
        for (name, mime, more, picture, shown) in [
            ("a.png", "image/png", "", Some("a.png"), true),
            ("a.png", "image/png", "", None, false),
            ("a.png", "image/png", "", Some("b.png"), false),
            ("a.png", "image/png", failed, Some("a.png"), false),
            ("a.heic", "image/heic", made, Some("a.heic as JPEG"), true),
            ("a.gif", "image/gif", "", Some("a.gif"), false),
            ("a.m4a", "audio/mp4", &heard, None, true),
            ("a.m4a", "audio/mp4", "", None, false),
            (
                "a.mp4",
                "video/mp4",
                &format!("{sound}{sheet}"),
                Some("a contact sheet"),
                false,
            ),
            ("a.tif", "image/x-tiff", made, Some("a.heic as JPEG"), false),
            ("a.pdf", "application/pdf", "", None, false),
        ] {
            let text = format!("these terms\n{}", note(name, mime, more));
            let mut blocks = vec![ContentBlock::text(&text)];
            blocks.extend(
                picture.map(|name| ContentBlock::media("data:x", "image/png", Some(name.into()))),
            );
            // No call says how much of a file it read.
            let input = json!({"command": "read /kept/1"});
            let history = [
                opening("f", blocks),
                Message::assistant(vec![ContentBlock::tool_use("c", "shell", input)]),
                Message::user(vec![ContentBlock::tool_result("c", "...", false)]),
            ];
            let mut sent = [said("f", "these terms", named(name, mime), json!({}))];
            assert_eq!(holds(&sent, &history), shown, "{name} {more} {picture:?}");
            // The turn that asked could open what came before the request.
            sent[0].before = true;
            assert!(holds(&sent, &history), "{name} before");
            assert!(!holds(&sent, &[]), "{name} before, but never told of");
        }
        let lost = json!({"attachment_errors": [{"name": "a.pdf", "reason": "gone"}]});
        let mut sent = [said("g", "", json!([]), lost)];
        let told = [opening(
            "f",
            vec![ContentBlock::text(
                "[attachment \"a.pdf\" could not be received: gone]",
            )],
        )];
        assert!(!holds(&sent, &told));
        sent[0].before = true;
        assert!(holds(&sent, &told) && !holds(&sent, &[]));
    }

    #[test]
    fn a_picture_that_newer_ones_leave_no_room_for_does_not_count() {
        let file = json!([{"handle": "attachment:chat:1", "mime": "image/png", "bytes": 3,
            "name": "a.png"}]);
        let sent = [said("f", "", file, json!({}))];
        let picture = |bytes: usize, name: &str| {
            let handle = format!("data:{}", "x".repeat(bytes));
            opening(
                "f",
                vec![ContentBlock::media(handle, "image/png", Some(name.into()))],
            )
        };
        let room = MAX_REQUEST_IMAGE_BYTES / 2;
        for (newer, shown) in [(room / 2, true), (room, false)] {
            let history = [picture(3, "a.png"), picture(newer, "b.png")];
            assert_eq!(holds(&sent, &history), shown, "{newer}");
        }
        let gone = format!("{SESSION_MEDIA_SCHEME}0");
        let gone = ContentBlock::media(gone, "image/png", Some("a.png".into()));
        assert!(!holds(&sent, &[opening("f", vec![gone])]));
    }
}
