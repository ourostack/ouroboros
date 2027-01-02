//! A person's feedback stays with the occasion. Nothing here adds words to the searchable diary or
//! a peer's board. [`super::applies`] shows them to a turn they bear on.

use super::peer_board::is_agent;
use crate::friend_context::FriendRoster;
use crate::nerves::friction;
use ouro_arc::{ArcStore, Moment, MomentKind, parse_iso8601_utc_ms};
use ouro_core::redact::SecretRedactor;
use ouro_core::{Effect, ToolContext, ToolDescriptor};
use ouro_mind::{DeskKind, DeskRecord, PSYCHE_FILES};
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, StaticFriends};
use ouro_sense_host::identity::group_chat;
use ouro_sense_sdk::InboundParams;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::{ErrorKind, Write};
use std::path::Path;

pub(crate) fn descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "record_feedback",
        "Keep what someone just corrected or loved, so you see it again when it next matters. Call it in the turn you hear it, without being asked, whenever it would hold another time too: their units or style, how a device or tool works, whose something is, who decides, where things go, what they were glad you did. That is `correction` or `praise`, with their own words and who may see them taken from the message. Skip it for a slip, a change of mind or a detail of this one job: just fix those. For a wrong fact that you wrote down somewhere, use `fact` once every copy is right. For a fault in a tool, default or check, use that kind: it gets a local issue and no lesson. Keep this out of general instructions. Needs Friend trust, Family for a fact check.",
        json!({
            "type":"object", "additionalProperties":false,
            "required":["about","kind","message","did"],
            "properties":{
                "about":{"type":"string","description":"One specific thing, such as the price line in a story."},
                "kind":{"type":"string","enum":["slip","fact","tool","default","check","correction","praise"]},
                "message":{"type":"string","description":"Their message id or inbound journal key here."},
                "did":{"type":"string","description":"What I had just done."},
                "wrong":{"type":"string","description":"For fact: the exact old claim to check for."},
                "fault":{"type":"string","description":"For a tool, default or check: what failed, without names, quotes or private details."},
                "lasts":{"type":"string","description":"For correction or praise: always if it would hold the next time too, which most do; until <ISO date or timestamp> if they gave an end; once if it was only about this occasion."},
                "tool":{"type":"string","description":"Only when using this tool."},
                "words":{"type":"array","items":{"type":"string"},"description":"Only with `tool`, for a remark about some uses of it: short text to look for in what the tool is given, such as a command's name. Not what they said, which is saved anyway."},
                "replay":{"type":"string","description":"Optional name of a synthetic case in replays/, without .json."}
            }
        }),
    ).with_effect(Effect::Write, false).in_chat()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Feedback {
    about: String,
    kind: String,
    message: String,
    did: String,
    #[serde(default)]
    wrong: String,
    #[serde(default)]
    fault: String,
    #[serde(default)]
    lasts: String,
    #[serde(default)]
    tool: String,
    #[serde(default)]
    words: Vec<String>,
    #[serde(default)]
    replay: String,
}

enum Action {
    FixHere,
    CheckFact,
    Repair,
    Keep { until: Option<u64> },
}

fn action(kind: &str, lasts: &str, sent_ms: u64) -> Result<Action, String> {
    match kind {
        "slip" => Ok(Action::FixHere),
        "fact" => Ok(Action::CheckFact),
        "tool" | "default" | "check" => Ok(Action::Repair),
        "correction" | "praise" => Ok(Action::Keep {
            until: deadline(lasts, sent_ms)?,
        }),
        _ => {
            Err("Choose slip, fact, tool, default, check, correction or praise for `kind`.".into())
        }
    }
}

/// Midnight at the start of a date, or the precise instant given. An unreadable end
/// must never extend a temporary request indefinitely.
fn deadline(lasts: &str, from: u64) -> Result<Option<u64>, String> {
    if matches!(lasts, "once" | "always") {
        return Ok(None);
    }
    let end = lasts
        .strip_prefix("until ")
        .ok_or("Set `lasts` to `once`, `until 2026-12-27T15:00:00Z` or `always`.")?;
    if !end.is_ascii() {
        return Err("Use an ISO date or timestamp after `until`.".into());
    }
    let ms = if end.len() == 10 {
        parse_iso8601_utc_ms(&format!("{end}T00:00:00Z"))
    } else {
        parse_iso8601_utc_ms(end)
    }
    .map_err(|e| format!("Check the end of `lasts`: {e}"))?;
    if ms <= from {
        return Err(
            "`lasts` must end after the message. For just this occasion use `once`.".into(),
        );
    }
    Ok(Some(ms))
}

struct Source {
    event: Moment,
    sent_ms: u64,
    thread: Option<String>,
    person: String,
    readers: BTreeSet<String>,
    tenant: Option<String>,
}

fn source(root: &Path, store: &ArcStore, session: &str, message: &str) -> Result<Source, String> {
    let missing = "Use the id of one person's text message in this chat, or its full journal key.";
    let found = store
        .moments_named(message, Some(session))
        .map_err(|e| e.to_string())?;
    // A handback and late media share the original id. Skip those rows even if
    // refused. A refused original must instead fail the lookup without reading its words.
    let sql = "SELECT CASE WHEN EXISTS (
                   SELECT 1 FROM control_flags WHERE name IN ('turn-refused:' || ?1, 'peer-refused:' || ?1) AND value = 1
               ) THEN 'null' ELSE json_extract(payload, '$.params') END
               FROM inbound_journal WHERE idempotency_key = ?1
               AND json_extract(payload, '$.side_turn') IS NULL
               AND json_extract(payload, '$.params.transport_meta.late_transcript') IS NOT 1
               AND NOT (transport = 'imessage' AND json_extract(payload, '$.params.idempotency_key') GLOB 'late-file:*')
               AND json_type(payload, '$.params') = 'object'
               AND transport = json_extract(payload, '$.params.transport')
               AND json_type(payload, '$.params.transport_meta.relay') IS NULL";
    let mut original = None;
    for event in found.into_iter().filter(|m| m.kind == MomentKind::Received) {
        let Some(raw) = store
            .find_payload(sql, &[&event.key])
            .map_err(|e| e.to_string())?
        else {
            continue;
        };
        let p: InboundParams = serde_json::from_value(raw).map_err(|_| missing)?;
        if original.replace((event, p)).is_some() {
            return Err(missing.into());
        }
    }
    let (event, p) = original.ok_or(missing)?;
    if !p.content_blocks.iter().any(
        |b| matches!(b, ouro_sense_sdk::ContentBlock::Text { text } if !text.trim().is_empty()),
    ) {
        return Err(missing.into());
    }
    let meta = &p.transport_meta;
    // Both Teams and iMessage supply text when only a file arrived.
    if matches!(
        event.text.as_str(),
        "[attachment]" | "[attachment could not be fetched]" | "[a file that is still on its way]"
    ) {
        return Err(missing.into());
    }
    let tenant = meta
        .get("tenant_id")
        .or_else(|| meta.get("tenantId"))
        .and_then(Value::as_str);
    let directory = StaticFriends(BundleFriends::new(root).records());
    let resolve = |handle: &str| {
        let mut matches = directory.0.iter().filter(|f| {
            f.external_ids
                .iter()
                .any(|id| id.matches(&p.transport, handle, tenant))
        });
        let friend = matches.next()?;
        (matches.next().is_none()
            && !friend.revoked()
            && !friend.id.trim().is_empty()
            && friend.admission_state.as_deref() != Some("unverified"))
        .then_some(friend)
    };
    let friend = resolve(&p.sender_external_id)
        .filter(|f| !is_agent(f))
        .ok_or(missing)?;
    let mut readers = BTreeSet::from([friend.id.clone()]);
    if let Some(group) = group_chat(&directory, &p.transport, tenant, meta) {
        let incomplete = "The original group roster is incomplete. Keep this in the chat.";
        if group.participants.is_empty()
            || meta["participants"].as_array().map(Vec::len) != Some(group.participants.len())
            || meta["participant_count"].as_u64() != Some(group.participants.len() as u64)
        {
            return Err(incomplete.into());
        }
        for member in group.participants {
            readers.insert(resolve(&member.handle).ok_or(incomplete)?.id.clone());
        }
    }
    Ok(Source {
        event,
        sent_ms: p.sent_at,
        thread: p.thread_id,
        person: friend.id.clone(),
        readers,
        tenant: tenant.map(str::to_owned),
    })
}

/// Don't rewrite unrelated history on a substring match. Let the agent correct the
/// sources with its usual editing tools, then recheck them all, without a search limit.
fn check_fact(root: &Path, person: &str, wrong: &str) -> Result<(), String> {
    if wrong.trim().is_empty() {
        return Err("Give `wrong`, the exact old claim, to check every copy.".into());
    }
    let roster = FriendRoster::load(root);
    let profile = roster
        .identity_for_turn(person)
        .profile_contains(wrong)
        .ok_or("Could not check this person's profile. Check their friend record and try again.")?;
    let impressions = ouro_arc::friend_impressions(&root.join("friends"), person)
        .map_err(|e| format!("Could not check this person's impressions: {e}"))?;
    if impressions
        .iter()
        .any(|i| i["text"].as_str().is_some_and(|s| s.contains(wrong)))
    {
        return Err("An active impression still has the old claim. Correct it in friends, then run record_feedback again.".into());
    }
    let desk = DeskRecord::new(root);
    let mut remaining = usize::from(profile);
    for kind in [DeskKind::Diary, DeskKind::Notes] {
        for entry in desk.entries(kind).map_err(|e| e.to_string())? {
            if kind == DeskKind::Notes
                && let Some(id) = entry
                    .name
                    .strip_prefix("friend-")
                    .and_then(|s| s.strip_suffix(".md"))
                && !roster
                    .resolve_reference(id)
                    .is_ok_and(|friend| friend.id == person)
            {
                continue;
            }
            if entry.content.contains(wrong) {
                remaining += 1;
            }
        }
    }
    for name in PSYCHE_FILES {
        let path = root.join("psyche").join(name);
        match std::fs::read_to_string(&path) {
            Ok(text) if text.contains(wrong) => remaining += 1,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(format!("Cannot check {name}: {e}")),
        }
    }
    if remaining != 0 {
        return Err(format!(
            "The old claim remains in {remaining} file(s). Use grep and edit_file for each copy of this person's fact, then run record_feedback again."
        ));
    }
    Ok(())
}

/// A second call can finish opening the issue but cannot widen the first call's scope.
fn save(root: &Path, path: &str, body: &Value) -> Result<(), String> {
    let dest = root.join(path);
    let dir = dest.parent().ok_or("Missing feedback directory.")?;
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        if !dir.symlink_metadata()?.is_dir() {
            return Err(std::io::Error::other(
                "feedback must be in a private directory, not a link",
            ));
        }
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        writeln!(tmp, "{body:#}")?;
        tmp.as_file().sync_all()?;
        match tmp.persist_noclobber(&dest) {
            Ok(_) => Ok(()),
            Err(e) if e.error.kind() == ErrorKind::AlreadyExists => {
                if dest.symlink_metadata()?.is_file()
                    && serde_json::from_slice::<Value>(&std::fs::read(&dest)?)? == *body
                {
                    return Ok(());
                }
                Err(std::io::Error::other(
                    "this message already has different feedback; check the original scope",
                ))
            }
            Err(e) => Err(e.error),
        }
    };
    write().map_err(|e| format!("Could not save feedback: {e}"))
}

pub(crate) fn record(
    root: &Path,
    store: Option<&ArcStore>,
    redactor: &SecretRedactor,
    now_ms: u64,
    input: &Value,
    ctx: &ToolContext,
) -> Result<String, String> {
    ctx.needs_friend("record_feedback")?;
    if !input["about"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty() && !s.contains(['\r', '\n']))
    {
        return Err("Write `about` first: the one thing this was about, on one line.".into());
    }
    let secret = "This includes a secret. Leave it out of feedback and keep it in the vault.";
    if redactor.redact_value(input) != *input {
        return Err(secret.into());
    }
    let f: Feedback =
        serde_json::from_value(input.clone()).map_err(|e| format!("Check record_feedback: {e}"))?;
    if f.did.trim().is_empty() || f.message.trim().is_empty() {
        return Err("Give their `message` id and what you just `did`.".into());
    }
    let store = store.ok_or("Open the chat's journal before recording feedback.")?;
    let source = source(root, store, ctx.starting_session(), &f.message)?;
    let event = source.event;
    let mut receipt = json!({"about":f.about, "saved":null, "issue":null});
    let id = format!("{:x}", Sha256::digest(event.key.as_bytes()));
    let fp = friction::canonical_fingerprint(None, "feedback", &id);
    let issue = matches!(f.kind.as_str(), "tool" | "default" | "check")
        .then(|| format!("desk/_friction/{fp}.json"));
    let lesson = format!("state/lessons/{id}.json");
    let repair = format!("state/feedback-repairs/{id}.json");
    let (path, other, body) = match action(&f.kind, &f.lasts, source.sent_ms)? {
        Action::FixHere => {
            receipt["next"] = json!("Fix only that slip now. No issue or lesson was saved.");
            return Ok(receipt.to_string());
        }
        Action::CheckFact => {
            ctx.needs_own("record_feedback")?;
            check_fact(root, &source.person, &f.wrong)?;
            receipt["checked"] = json!(
                "No exact copy remains in their profile, active impressions, the diary, applicable notes or psyche. Check any other place you used the fact."
            );
            return Ok(receipt.to_string());
        }
        Action::Repair => {
            if f.fault.trim().is_empty() || f.fault.contains(event.text.trim()) {
                return Err("Name the `fault` to fix, without quoting the person or giving private details.".into());
            }
            let detail = json!({
                "about":f.about, "kind":f.kind, "fault":f.fault, "did":f.did,
                "key":event.key, "place":event.session, "thread":source.thread,
                "tenant":source.tenant, "readers":source.readers, "person":source.person,
                "at_ms":source.sent_ms
            });
            (repair, lesson, detail)
        }
        Action::Keep { until } => {
            let replay = match f.replay.as_str() {
                "" => None,
                name if name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) =>
                {
                    Some(format!("replays/{name}.json"))
                }
                _ => {
                    return Err(
                        "Use the synthetic replay's plain name, without folders or extension."
                            .into(),
                    );
                }
            };
            let tool = (!f.tool.is_empty())
                .then_some(f.tool)
                .into_iter()
                .collect::<Vec<_>>();
            let body = json!({
                "about":f.about, "kind":f.kind, "said":event.text,
                "message":event.message_id.as_ref().unwrap_or(&event.key), "key":event.key,
                "at_ms":source.sent_ms, "received_ms":event.at_ms, "place":event.session,
                "thread":source.thread, "tenant":source.tenant, "readers":source.readers,
                "lasts":f.lasts, "until_ms":until, "did":f.did,
                "applies":{"person":[source.person], "job":[f.about], "tool":tool, "words":f.words},
                "line":issue, "replay":replay
            });
            receipt["saved"] = json!(lesson);
            receipt["said_at"] = json!(ouro_arc::format_iso8601_utc(source.sent_ms));
            receipt["lasts"] = json!(f.lasts);
            receipt["next"] = json!(if until.is_some() {
                "Already saved for this person and job. The end time is a cutoff, not a repeating schedule. After it, carry on as usual. Don't add a standing rule."
            } else {
                "Already saved for this person and job. Don't add a separate standing rule."
            });
            (lesson, repair, body)
        }
    };
    if redactor.redact_value(&body) != body {
        return Err(secret.into());
    }
    if !root
        .join("state")
        .symlink_metadata()
        .is_ok_and(|m| m.is_dir())
    {
        return Err(
            "Open the bundle's local state directory before saving feedback. It cannot be a link."
                .into(),
        );
    }
    // The desk may sync. Only the local state file holds the agent's free text.
    let report = issue.as_ref().map(|_| friction::Report {
        component: format!("feedback:{}", f.kind),
        severity: "medium".into(),
        fingerprint: None,
        symptom: "Review what allowed this mistake on the machine that recorded it.".into(),
        evidence: Some(path.clone()),
        suggested_fix: None,
        board: None,
    });
    friction::record_private_once(root, &fp, report, now_ms, || {
        if root.join(other).try_exists().map_err(|e| e.to_string())? {
            return Err(
                "This message already has a different kind of feedback. Check the original scope."
                    .into(),
            );
        }
        save(root, &path, &body)
    })
    .map_err(|e| format!("Could not finish saving feedback and its local issue: {e}"))?;
    receipt["issue"] = json!(issue);
    Ok(receipt.to_string())
}

#[cfg(test)]
mod tests;
