//! Whether all that was said in a chat since a request for a yes is in front of whoever decides on
//! that yes. Words go missing in many ways: a model refuses them, a turn fails on them, they come
//! in another thread, a long chat is trimmed. So this looks for each message, whole, in what the
//! decision is made from, and whatever isn't there counts as unread.

use crate::{neutralize_turn_context_tags, resume};
use ouro_arc::{ALONE, ArcStore};
use ouro_core::{ContentBlock, Message, Role};
use ouro_mind::prompt::turn_context_of;
use ouro_sense_host::host::{bears_on_a_yes, session_of_message};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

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
           'decided', json(iif(decided, 'true', 'false')),
           'somebody_else', json(iif(somebody_else, 'true', 'false')))) FROM (
         SELECT i.idempotency_key AS key, i.payload, f.at IS NOT NULL AS refused,
           (max(i.received_at_ms, coalesce(t.last_started_ms, 0)), i.seq) > (CAST(?1 AS INTEGER),
             coalesce((SELECT seq FROM inbound_journal WHERE idempotency_key = ?2), 0)) AS since,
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
    let (chat, thread) = session
        .split_once('#')
        .map_or((session, None), |(chat, thread)| (chat, Some(thread)));
    if let Some((transport, conversation)) = chat.split_once(':') {
        for (key, sent_thread, words, files) in
            arc.sent_messages_since(transport, conversation, at_ms)?
        {
            if sent_thread.as_deref() != thread
                && !ouro_arc::UNIFIED_THREAD_TRANSPORTS.contains(&transport)
            {
                let mut message = format!("[You sent in another thread]\n{words}");
                if !files.is_empty() {
                    message.push_str(&format!(
                        "\n[Sent attachments: {}]",
                        serde_json::to_string(&files)?
                    ));
                }
                said.push(Said {
                    key: format!("sent:{key}"),
                    payload: serde_json::json!({
                        "session": session, "message": message, "media": files
                    }),
                    refused: false,
                    unanswered: true,
                    before: false,
                    decided: false,
                    somebody_else: false,
                });
            }
        }
    }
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
        (session.strip_prefix(&chat))
            .is_some_and(|thread| matches!(thread.chars().next(), None | Some('#')))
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

    fn lost_a_file(&self) -> bool {
        let lost = &self.payload["params"]["transport_meta"]["attachment_errors"];
        lost.as_array().is_some_and(|lost| !lost.is_empty())
    }
}

/// What one message of the history shows.
struct Shown<'a> {
    turn: Option<&'a str>,
    lines: Vec<String>,
    pictures: Vec<&'a str>,
    calls: Vec<(&'a str, &'a str, &'a Value)>,
    answered: Vec<(&'a str, Option<&'a str>, Vec<&'a str>)>,
}

/// The lines of `text` that say something, as they are compared. What a later turn quotes of a
/// message it makes up for is marked `>`.
fn lines(text: &str) -> impl Iterator<Item = String> + '_ {
    let lines = text.lines().map(str::trim);
    let lines = lines.map(|line| line.strip_prefix("> ").unwrap_or(line).trim());
    lines.filter(|line| !line.is_empty()).map(String::from)
}

impl<'a> Shown<'a> {
    fn of(turn: Option<&'a str>, content: &'a [ContentBlock]) -> Self {
        let mut shown = Self {
            turn,
            lines: Vec::new(),
            pictures: Vec::new(),
            calls: Vec::new(),
            answered: Vec::new(),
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
                } => shown.pictures.push(alt_text.as_ref().unwrap_or(handle)),
                ContentBlock::ToolUse {
                    id, name, input, ..
                } => shown.calls.push((id, name, input)),
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    media,
                    ..
                } => {
                    let pictures = media
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Media {
                                handle, mime_type, ..
                            } if !*is_error && mime_type.starts_with("image/") => {
                                Some(handle.as_str())
                            }
                            _ => None,
                        })
                        .collect();
                    shown.answered.push((
                        tool_use_id,
                        (!*is_error).then_some(content.as_str()),
                        pictures,
                    ));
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
}

/// Whether all of `since` is in `history`, or `queued` for the turn that reads it, as `clean` has
/// people's words. `answer` is the message that said yes. What came after the request can
/// only be held by what stands there from the first of it on.
pub(crate) fn holds_all(
    since: &[Said],
    answer: Option<&str>,
    history: &[Message],
    queued: &[ContentBlock],
    clean: impl Fn(&str) -> String,
) -> bool {
    let after = since.iter().filter(|said| !said.before);
    let keys: HashSet<&str> = after.map(|said| &*said.key).collect();
    let theirs = |m: &Message| resume::turn_key(m).is_some_and(|key| keys.contains(key));
    let first = history.iter().position(theirs).unwrap_or(history.len());
    let mut shown = Vec::new();
    let sent = |(_, m): &(usize, &Message)| m.removed.is_none();
    let mut behind = 0;
    for (at, m) in history.iter().enumerate().filter(sent) {
        behind += usize::from(at < first);
        // Only what the harness wrote above a message is in its context.
        let context = usize::from(turn_context_of(m).is_some());
        let mut of = Shown::of(resume::turn_key(m), &m.content[context..]);
        if m.role != Role::User {
            of.lines.clear();
            of.pictures.clear();
        }
        shown.push(of);
    }
    shown.push(Shown::of(None, queued));

    let answer = answer.and_then(|key| since.iter().find(|said| said.key == key));
    let again = |said: &Said| {
        answer.is_some_and(|yes| {
            said.key == yes.key || said.words() == yes.words() && said.files().is_empty()
        })
    };
    let mut wanted: Vec<_> = (since.iter().filter(|said| said.bears() && !again(said)))
        .map(|said| (said, lines(&said.words()).collect::<Vec<_>>()))
        .collect();
    if wanted.iter().any(|(said, _)| said.lost_a_file()) {
        return false;
    }
    let files = |(said, _): &(&Said, _)| {
        let from = if said.before { 0 } else { behind };
        // unseen: only where to look from, nothing is left out
        let opens = |file: &Value| is_opened(&said.key, file, &shown[from..]);
        said.files().iter().all(opens)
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

/// Whether the `file` that came with the message `key` is in `shown`: its picture, what is said in
/// it, or a call that opened it.
fn is_opened(key: &str, file: &Value, shown: &[Shown<'_>]) -> bool {
    let named = |field: &str| file[field].as_str().unwrap_or_default();
    let handle = named("handle");
    let mut paths = vec![handle, named("original"), named("path")];
    for m in shown {
        let about = m.about(handle);
        let notes = about.unwrap_or_default();
        let made = notes
            .iter()
            .find_map(|l| l.strip_prefix("[attached below: ")?.strip_suffix(']'));
        let pictured =
            (m.pictures.iter()).any(|p| [handle, named("name")].contains(p) || made == Some(p));
        let heard = |l: &String| l.contains(" (machine transcript; may mishear words): ");
        if (about.is_some() || m.turn == Some(key)) && pictured || notes.iter().any(heard) {
            return true;
        }
        let path = notes.first().and_then(|l| l.rsplit_once(" bytes at "));
        paths.extend(path.and_then(|(_, path)| path.strip_suffix(']')));
    }
    paths.retain(|path| !path.is_empty());
    let mut total = None;
    let mut read = HashSet::new();
    let mut resolved = HashMap::new();
    for (at, message) in shown.iter().enumerate() {
        for (id, content, pictures) in &message.answered {
            let batch = shown[..at]
                .iter()
                .rposition(|message| message.calls.iter().any(|(call, _, _)| call == id));
            let Some(batch) = batch else {
                continue;
            };
            let occurrence = resolved.entry((batch, *id)).or_insert(0);
            let call = shown[batch]
                .calls
                .iter()
                .filter(|(call, _, _)| call == id)
                .nth(*occurrence);
            *occurrence += 1;
            let Some((_, name, input)) = call else {
                continue;
            };
            let Some(content) = content else {
                continue;
            };
            let same_file = input["path"]
                .as_str()
                .is_some_and(|path| paths.contains(&path));
            if *name == "view_image" && same_file && !pictures.is_empty() {
                return true;
            }
            if *name != "read_file" || !same_file {
                continue;
            }
            if let Some((start, end, lines)) = file_range(content) {
                if total.is_some_and(|total| total != lines) {
                    return false;
                }
                total = Some(lines);
                read.extend(start..=end);
            }
        }
    }
    total.is_some_and(|total| (1..=total).all(|line| read.contains(&line)))
}

fn file_range(content: &str) -> Option<(usize, usize, usize)> {
    if content == "[empty file; 0 lines]" {
        return Some((1, 0, 0));
    }
    let (body, footer) = content.rsplit_once('\n')?;
    if footer.contains(" cut to ") || footer.contains("bytes that are not UTF-8") {
        return None;
    }
    let range = footer
        .strip_prefix("[lines ")?
        .strip_suffix(']')?
        .split(';')
        .next()?;
    let (range, total) = range.split_once(" of ")?;
    let (start, end) = range.split_once('-')?;
    let (start, end, total) = (
        start.parse::<usize>().ok()?,
        end.parse::<usize>().ok()?,
        total.parse::<usize>().ok()?,
    );
    let complete = start > 0
        && start <= end
        && end <= total
        && body.lines().count() == end - start + 1
        && body.lines().enumerate().all(|(i, line)| {
            line.split_once('\t')
                .is_some_and(|(number, _)| number.trim().parse::<usize>() == Ok(start + i))
        });
    complete.then_some((start, end, total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOTE: &str =
        "[attachment attachment:chat:1 \"terms.pdf\" application/pdf 3 bytes at /kept/1.pdf]";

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
        holds_all(since, None, history, &[], |words: &str| words.to_string())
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
    fn a_picture_is_bound_to_its_successful_exact_view_result() {
        for failed_first in [false, true] {
            let calls = Message::assistant(vec![
                ContentBlock::tool_use("same", "view_image", json!({"path": "/kept/a/terms.png"})),
                ContentBlock::tool_use("same", "view_image", json!({"path": "/kept/b/terms.png"})),
            ]);
            let picture = ContentBlock::media(
                "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
                "image/png",
                Some("terms.png".into()),
            );
            let mut first = ContentBlock::tool_result("same", "metadata or failure", failed_first);
            if failed_first && let ContentBlock::ToolResult { media, .. } = &mut first {
                media.push(picture.clone());
            }
            let mut second = ContentBlock::tool_result("same", "Loaded image", false);
            if let ContentBlock::ToolResult { media, .. } = &mut second {
                media.push(picture);
            }
            let results = Message::user(vec![first, second]);
            let shown = [
                Shown::of(None, &calls.content),
                Shown::of(None, &results.content),
            ];
            let a =
                json!({"handle": "attachment:a", "path": "/kept/a/terms.png", "name": "terms.png"});
            let b =
                json!({"handle": "attachment:b", "path": "/kept/b/terms.png", "name": "terms.png"});
            assert!(!is_opened("a", &a, &shown));
            assert!(is_opened("b", &b, &shown));
        }
    }

    #[test]
    fn a_file_counts_once_it_was_opened() {
        let file = json!([{"handle": "attachment:chat:1", "mime": "application/pdf", "bytes": 3,
            "name": "terms.pdf"}]);
        let sent = [said("f", "these terms", file, json!({}))];
        let text = format!("these terms\n{NOTE}");
        let only = |text: &str| opening("f", vec![ContentBlock::text(text)]);
        let opens = |path: &str| {
            let input = json!({"path": path});
            Message::assistant(vec![ContentBlock::tool_use("c", "read_file", input)])
        };
        let done = |failed| {
            Message::user(vec![ContentBlock::tool_result(
                "c",
                "     1\tupdated terms\n[lines 1-1 of 1]",
                failed,
            )])
        };
        assert!(!holds(&sent, &[only(&text)]));
        for (path, failed, shown) in [
            ("/kept/1.pdf", false, true),
            ("/kept/1.pdf", true, false),
            ("/kept/2.pdf", false, false),
        ] {
            let history = [only(&text), opens(path), done(failed)];
            assert_eq!(holds(&sent, &history), shown, "{path} {failed}");
        }
        for (name, content) in [
            ("stat", "     1\tupdated terms\n[lines 1-1 of 1]"),
            ("read_file", "metadata only"),
            (
                "read_file",
                "     1\tpartial terms\n[lines 1-1 of 2; continue with start_line 2]",
            ),
            (
                "read_file",
                "     1\tcut terms\n[lines 1-1 of 1; 1 long line cut to 100 characters]",
            ),
            (
                "read_file",
                "[earlier contents discarded]\n[lines 1-1 of 1]",
            ),
        ] {
            let call = Message::assistant(vec![ContentBlock::tool_use(
                "c",
                name,
                json!({"path": "/kept/1.pdf"}),
            )]);
            let result = Message::user(vec![ContentBlock::tool_result("c", content, false)]);
            assert!(
                !holds(&sent, &[only(&text), call, result]),
                "{name}: {content}"
            );
        }
        let second = Message::assistant(vec![ContentBlock::tool_use(
            "c2",
            "read_file",
            json!({"path": "/kept/1.pdf", "start_line": 2}),
        )]);
        let first_part = Message::user(vec![ContentBlock::tool_result(
            "c",
            "     1\tfirst term\n[lines 1-1 of 2; continue with start_line 2]",
            false,
        )]);
        let second_part = Message::user(vec![ContentBlock::tool_result(
            "c2",
            "     2\tlast term\n[lines 2-2 of 2]",
            false,
        )]);
        assert!(holds(
            &sent,
            &[
                only(&text),
                opens("/kept/1.pdf"),
                first_part,
                second,
                second_part
            ]
        ));
        let wrong = Message::assistant(vec![ContentBlock::tool_use(
            "c",
            "read_file",
            json!({"path": "/kept/2.pdf"}),
        )]);
        let wrong_result = done(false);
        let failed = done(true);
        assert!(!holds(
            &sent,
            &[
                only(&text),
                wrong.clone(),
                wrong_result.clone(),
                opens("/kept/1.pdf"),
                failed
            ]
        ));
        assert!(holds(
            &sent,
            &[
                only(&text),
                wrong,
                wrong_result,
                opens("/kept/1.pdf"),
                done(false)
            ]
        ));
        for succeeds in [false, true] {
            let calls = Message::assistant(vec![
                ContentBlock::tool_use("c", "read_file", json!({"path": "/kept/2.pdf"})),
                ContentBlock::tool_use("c", "read_file", json!({"path": "/kept/1.pdf"})),
            ]);
            let results = Message::user(vec![
                ContentBlock::tool_result("c", "     1\tother terms\n[lines 1-1 of 1]", false),
                ContentBlock::tool_result(
                    "c",
                    "     1\tupdated terms\n[lines 1-1 of 1]",
                    !succeeds,
                ),
            ]);
            assert_eq!(holds(&sent, &[only(&text), calls, results]), succeeds);
        }
        let heard = "voice note (machine transcript; may mishear words): four";
        assert!(holds(&sent, &[only(&format!("{text}\n{heard}"))]));
        let picture = ContentBlock::media("data:x", "image/png", Some("terms.pdf".into()));
        let seen = opening("f", vec![ContentBlock::text(&text), picture]);
        assert!(holds(&sent, &[seen]));
        let lost = json!({"attachment_errors": [{"name": "terms.pdf", "reason": "gone"}]});
        assert!(!holds(
            &[said("f", "these terms", json!([]), lost)],
            &[only(&text)]
        ));
    }
}
