//! May this be shown here? The one answer for words from another chat, asked before they are added
//! to a turn.
//!
//! What somebody asked to have kept from a person, or from everybody, isn't shown where that person
//! reads, and neither is that they asked. friends keeps what they said as a stated limit, with who
//! it keeps it from and the chat it was said in. While it holds, that whole chat is held back there,
//! and what was made from it: which of its words the limit meant isn't on record. Only somebody's
//! own words count. What the agent worries about by itself holds nothing back.
//!
//! The owner's own chat is shown all of it. So is one where everybody reading was there when it was
//! said.

use super::limits::{Limit, holds_now, stated};
use super::now_board::sender_of;
use crate::heart::hand_off::job_in;
use crate::sense_bridge::transport_in;
use ouro_arc::{ArcStore, KIND_SCHEDULED_TASKS, Moment, Place, parse_iso8601_utc_ms};
use ouro_core::waiting::BESIDE;
use ouro_mind::now::Piece;
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord};
use ouro_sense_host::identity::{GroupChat, group_chat};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;

/// Said in every Family chat but the owner's own, whether or not anything is kept from it: a line that came only with a
/// secret would tell there is one.
const ALWAYS_SAID: &str = "here you aren't shown what somebody asked you to keep from a person who \
     reads this chat, nor whether anybody did. This line is in every Family chat but your owner's own, \
     so it says nothing of this one";

/// Who reads a turn's chat, and what is kept from them.
#[derive(Debug, Clone, Default)]
pub(crate) struct Shown {
    /// By friend id. Empty for the agent's own turns and the owner's.
    readers: BTreeSet<String>,
    /// Their first names, as a peer's limits name people.
    names: BTreeSet<String>,
    /// The chats held back from them, without a thread.
    chats: BTreeSet<String>,
    /// What the limits that hold them back say.
    limits: BTreeSet<String>,
}

/// The friends who read `chat`, by the last message there up to `at_ms`. `None` when it can't say.
fn readers_of(arc: &ArcStore, root: &Path, chat: &str, at_ms: u64) -> Option<BTreeSet<String>> {
    let (transport, conversation) = without_thread(chat).split_once(':')?;
    let sql = "SELECT json_extract(payload, '$.params') FROM inbound_journal
        WHERE transport = ?1 AND json_extract(payload, '$.params.conversation_id') = ?2
        AND received_at_ms <= CAST(?3 AS INTEGER) ORDER BY seq DESC LIMIT 1";
    let found = arc.find_payload(sql, &[transport, conversation, &at_ms.to_string()]);
    let params = found.ok()??;
    let meta = &params["transport_meta"];
    let tenant = meta.get("tenant_id").or_else(|| meta.get("tenantId"));
    let tenant = tenant.and_then(Value::as_str);
    let friends = BundleFriends::new(root);
    let Some(group) = group_chat(&friends, transport, tenant, meta) else {
        let who = params["sender_external_id"].as_str()?;
        let who = friends.lookup_in_tenant(transport, who, tenant)?;
        return Some(BTreeSet::from([who.id]));
    };
    let count = u64::try_from(group.participants.len()).ok()?;
    if count == 0 || meta["participant_count"].as_u64() != Some(count) {
        return None;
    }
    let ids = group.participants.into_iter().map(|p| Some(p.friend?.1));
    ids.collect()
}

fn without_thread(chat: &str) -> &str {
    chat.split_once('#').map_or(chat, |(chat, _)| chat)
}

/// The chat `session` works for: its own, or the one a job or a habit was asked for in.
fn chat_behind(arc: &ArcStore, session: &str) -> Option<String> {
    let session = session.split("/sub-").next().unwrap_or(session);
    let session = session.strip_suffix(BESIDE).unwrap_or(session);
    match arc.source_for_session(session, None).ok()?.place {
        Place::Chat(chat) => Some(without_thread(&chat).to_owned()),
        Place::Unknown => None,
    }
}

impl Shown {
    /// What `session`'s turn may be shown, `friend` being whom it answers and `group` who else
    /// reads along.
    pub(crate) fn to(
        arc: &ArcStore,
        root: &Path,
        session: &str,
        friend: Option<&str>,
        group: Option<&GroupChat>,
        now_ms: u64,
    ) -> Self {
        let friends = BundleFriends::new(root).records();
        let mut readers: BTreeSet<String> = friend.map(str::to_owned).into_iter().collect();
        let others = group.into_iter().flat_map(|g| &g.participants);
        readers.extend(others.filter_map(|p| Some(p.friend.as_ref()?.1.clone())));
        // A job, a habit or an approved turn doesn't say who reads what it writes. Its chat does.
        let mut reads = |chat: &str| {
            readers.extend(readers_of(arc, root, chat, now_ms).unwrap_or_default());
        };
        if let Some(chat) = chat_behind(arc, session) {
            reads(&chat);
        }
        if let Some(id) = job_in(session)
            && let Ok(Some(task)) = arc.get_scheduled_task(id)
            && let (Some(sense), Some(to)) =
                (&task.body.target_sense, &task.body.target_conversation_id)
        {
            reads(&format!("{}:{to}", transport_in(root, sense)));
        }
        let owner = ouro_sense_host::friends::owner_of(friends.iter().cloned());
        if owner.is_some_and(|owner| readers.iter().all(|id| *id == owner.id)) {
            return Self::default();
        }
        Self::with_readers(arc, root, &friends, readers, now_ms)
    }

    fn with_readers(
        arc: &ArcStore,
        root: &Path,
        friends: &[FriendRecord],
        readers: BTreeSet<String>,
        now_ms: u64,
    ) -> Self {
        let named = friends.iter().filter(|f| readers.contains(&f.id));
        let mut shown = Self {
            names: named.filter_map(super::peer_board::first).collect(),
            readers,
            ..Self::default()
        };
        if shown.readers.is_empty() {
            return shown;
        }
        for limit in stated(root) {
            if !holds_now(&limit, now_ms) || !shown.keeps(&limit) {
                continue;
            }
            let said: Vec<(String, u64)> = (limit["evidence"].as_array().into_iter().flatten())
                .filter_map(|said| {
                    let (sense, conversation) = said["room"].as_str()?.split_once(':')?;
                    let at = parse_iso8601_utc_ms(said["at"].as_str()?).ok()?;
                    let chat = format!("{}:{conversation}", transport_in(root, sense));
                    Some((without_thread(&chat).to_owned(), at))
                })
                .collect();
            let heard = |(chat, at): &(String, u64)| {
                readers_of(arc, root, chat, *at)
                    .is_some_and(|there| shown.readers.is_subset(&there))
            };
            let (heard, kept): (Vec<_>, Vec<_>) = said.into_iter().partition(heard);
            if heard.is_empty() {
                let text = limit["text"].as_str().unwrap_or_default();
                shown.limits.insert(text.to_owned());
                shown.chats.extend(kept.into_iter().map(|(chat, _)| chat));
            }
        }
        shown
    }

    /// Whether `limit` keeps something from a reader. One that only says how to treat somebody
    /// ("don't text her") is `secret: false`. friends takes one that doesn't say for a secret, and
    /// one somebody set about themselves for none.
    fn keeps(&self, limit: &Value) -> bool {
        let secret = limit["secret"].as_bool();
        let (about, by) = (limit["about"]["person"].as_str(), limit["saidBy"].as_str());
        if by == Some("agent") || secret == Some(false) {
            return false;
        }
        match about {
            Some(about) if Some(about) == by => {
                secret == Some(true) && self.readers.iter().any(|reader| reader != about)
            }
            Some(about) => self.readers.contains(about),
            None => limit["about"]["room"].is_string(),
        }
    }

    /// Whether what `session` said, was told or made may be shown here. One whose chat isn't known
    /// may, as before places were kept.
    pub(crate) fn session(&self, arc: &ArcStore, session: &str) -> bool {
        self.chats.is_empty()
            || chat_behind(arc, session).is_none_or(|chat| !self.chats.contains(&chat))
    }

    /// Whether the job `id`, and what it asks, may be shown here.
    pub(crate) fn task(&self, arc: &ArcStore, id: &str) -> bool {
        self.chats.is_empty()
            || match arc.record_source(KIND_SCHEDULED_TASKS, id) {
                Ok(source) => self.place(&source.place),
                Err(_) => false,
            }
    }

    pub(crate) fn place(&self, place: &Place) -> bool {
        match place {
            Place::Chat(chat) => !self.chats.contains(without_thread(chat)),
            Place::Unknown => true,
        }
    }

    /// Whether `m` may be shown here: both the chat it went to and the one that sent it must be.
    pub(crate) fn moment(&self, arc: &ArcStore, m: &Moment) -> bool {
        self.session(arc, &m.session)
            && sender_of(&m.key).is_none_or(|from| self.session(arc, from))
    }

    pub(crate) fn limit(&self, limit: &Limit) -> bool {
        // A peer's names people by first name, and one from before this doesn't say if it's secret.
        let from_peer = limit.rests_on.is_empty();
        let names_a_reader = self.names.contains(&limit.about);
        let kept_by_a_peer = from_peer && limit.secret != Some(false) && names_a_reader;
        !self.limits.contains(&limit.text) && !kept_by_a_peer
    }

    /// friends' picture without the lines that tell of a limit held back here. friends shows a
    /// person's limits wherever they are.
    pub(crate) fn picture(&self, mut pieces: Vec<Piece>) -> Vec<Piece> {
        let tells = |line: &str| {
            line.contains(", limit")
                && (self.limits.iter()).any(|said| line.contains(&format!("\"{said}\"")))
        };
        for piece in &mut pieces {
            if self.limits.iter().any(|said| piece.text.contains(said)) {
                let kept: Vec<&str> = piece.text.split('\n').filter(|l| !tells(l)).collect();
                piece.text = kept.join("\n");
            }
        }
        pieces
    }

    /// What a turn that others than the owner read is told of all this.
    pub(crate) fn always_said(&self) -> Option<&'static str> {
        (!self.readers.is_empty()).then_some(ALWAYS_SAID)
    }
}

#[cfg(test)]
mod tests {
    /// Every spot that adds words to a turn, and how the one question above is answered there. A
    /// new one fails here until it asks [`super::Shown`] or says why it needn't.
    const SPOTS: &[(&str, &str, &str)] = &[
        ("lib.rs", "&news", "what this chat got since"),
        (
            "lib.rs",
            "request_lines",
            "this chat's own sends and questions",
        ),
        ("lib.rs", "REMARK", "a fixed line"),
        ("lib.rs", "&self.redactor.redact(&who)", "who the reader is"),
        (
            "lib.rs",
            "&self.redactor.redact(&owed)",
            "the reader's own asks",
        ),
        ("lib.rs", "pieces", "asks: Shown::picture"),
        (
            "lib.rs",
            "&limits.unwrap_or_default()",
            "asks: limits::told",
        ),
        (
            "lib.rs",
            "room_left::redacted(lines, hide)",
            "asks: now_board::View",
        ),
        ("lib.rs", "&injected.join(\"\\n\")", "what hooks add"),
        (
            "lib.rs",
            "&started.injected_context.join(\"\\n\")",
            "what hooks add",
        ),
        (
            "lib.rs",
            "&said.unwrap_or_default()",
            "rulings: Applies has its own audience",
        ),
        (
            "lib.rs",
            "&read.unwrap_or_default()",
            "how this chat's own room reads",
        ),
        (
            "lib.rs",
            "&cards.related.unwrap_or_default()",
            "not yet: a card has no chat on record",
        ),
        (
            "lib.rs",
            "&cards.changed.unwrap_or_default()",
            "not yet: a card has no chat on record",
        ),
        (
            "lib.rs",
            "after_cards.trim_start_matches('\\n')",
            "what the spots above it added",
        ),
        (
            "lib.rs",
            "&late_skills(history)",
            "skills, by this chat's words",
        ),
        ("lib.rs", "news", "what this chat got since"),
        (
            "rest.rs",
            "&daemon.redactor.redact(&facts)",
            "this room's own facts",
        ),
        ("rest.rs", "vec![line]", "this chat's own rhythm"),
        ("version_notice.rs", "&text", "what a release changed"),
        ("heart/scheduler.rs", "&line", "what started the habit"),
        (
            "heart/scheduler.rs",
            "&self.redactor.redact(&text)",
            "costs by session name",
        ),
        (
            "heart/scheduler.rs",
            "&limits.unwrap_or_default()",
            "asks: limits::told",
        ),
        (
            "heart/scheduler.rs",
            "&text",
            "asks: inner::shared_now, by its View",
        ),
        (
            "heart/scheduler.rs",
            "&said.unwrap_or_default()",
            "rulings: Applies has its own audience",
        ),
        (
            "heart/scheduler.rs",
            "&about_tools.unwrap_or_default()",
            "what was said of its tools",
        ),
        ("lib.rs", "&row", "what the sender says of themselves"),
        ("lib.rs", "&text", "a newer model is out"),
        ("lib.rs", "&text", "what was said of its tools"),
        ("lib.rs", "&text", "asks: inner::with_desk, by its View"),
        ("lib.rs", "&text", "this chat's own failed turns"),
        (
            "lib.rs",
            "&self.redactor.redact(&text)",
            "costs, by session name",
        ),
        (
            "lib.rs",
            "&self.redactor.redact(&text)",
            "what other copies sent from this chat",
        ),
        (
            "lib.rs",
            "&self.redactor.redact(&text)",
            "what cut-off turns here sent",
        ),
        ("rest.rs", "&line", "what this chat is owed"),
        ("rest.rs", "&line", "what nobody answered in this chat"),
    ];

    /// What each push in `source` adds to a turn's evidence.
    fn added(source: &str) -> Vec<String> {
        let mut code = String::new();
        let mut parts = source.split("\n#[cfg(test)]\n");
        code.push_str(parts.next().unwrap());
        for part in parts {
            let item = part.lines().find(|line| !line.starts_with("#["));
            let tests = item.is_some_and(|line| line.starts_with("mod ") && line.ends_with('{'));
            code.push('\n');
            code.push_str(match tests {
                true => part.split_once("\n}\n").map_or("", |(_, after)| after),
                false => part,
            });
        }
        let code = code.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut added = Vec::new();
        for call in ["push_line(", "can_wait.push(", "can_wait.push_board("] {
            for (at, _) in code.match_indices(call) {
                let rest = code[at + call.len()..].trim_start();
                let Some(rest) = (["&mut evidence,", "evidence,"].iter())
                    .find_map(|first| rest.strip_prefix(first))
                else {
                    continue;
                };
                let mut depth = 0;
                let end = rest.find(|c| {
                    depth += i32::from(c == '(') - i32::from(c == ')');
                    depth < 0
                });
                added.push(rest[..end.unwrap()].trim().trim_end_matches(',').to_owned());
            }
        }
        added
    }

    #[test]
    fn a_new_spot_that_adds_words_without_asking_fails_the_build() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut folders = vec![src.clone()];
        let mut found = Vec::new();
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let file = path.strip_prefix(&src).unwrap().to_str().unwrap();
                    let file = file.replace('\\', "/");
                    let words = added(&std::fs::read_to_string(&path).unwrap());
                    found.extend(words.into_iter().map(|words| (file.clone(), words)));
                }
            }
        }
        // One row for each, so another with a name already here is new too.
        let mut listed: Vec<(String, String)> = (SPOTS.iter())
            .map(|(file, words, _)| ((*file).to_owned(), (*words).to_owned()))
            .collect();
        found.retain(|spot| {
            let at = listed.iter().position(|row| row == spot);
            at.map(|at| listed.remove(at)).is_none()
        });
        assert!(
            found.is_empty(),
            "ask `Shown`, then list it in SPOTS: {found:#?}"
        );
        assert!(listed.is_empty(), "gone from the code: {listed:#?}");
    }
}
