//! Only the original chat gets a finished result. An imported card can name several
//! asks; none of its text, including the requester's name, is a delivery address.

use crate::Daemon;
use ouro_arc::{ArcStore, KIND_OBLIGATIONS, Place, SideEffectStatus};
use ouro_core::Trust;
use ouro_mind::bundle::{DeskRoots, split_frontmatter};
use ouro_sense_host::friends::{BundleFriends, FriendDirectory};
use ouro_sense_host::host::{CARD_REPORT_PREFIX, Host};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

pub(in crate::heart) struct Pending {
    pub(super) key: String,
    id: String,
    file: PathBuf,
}

fn pending_row(card: &str, id: &str) -> bool {
    let Some((fields, body)) = split_frontmatter(card) else {
        return false;
    };
    let marker = format!("- Old record: `{id}`");
    if fields.get("status").map(String::as_str) != Some("processing")
        || !body.lines().any(|line| line == marker)
    {
        return false;
    }
    let mut rows = body
        .lines()
        .skip_while(|line| !line.trim().eq_ignore_ascii_case("## steps"))
        .skip(1)
        .skip_while(|line| line.trim().is_empty())
        .take_while(|line| line.starts_with('|'))
        .map(|line| line.split('|').map(str::trim))
        .filter_map(|mut cells| match cells.nth(1)? {
            "tell-the-person" => cells.nth(2),
            _ => None,
        });
    rows.next() == Some("pending") && rows.next().is_none()
}

fn key(id: &str) -> String {
    format!("{CARD_REPORT_PREFIX}{:x}", Sha256::digest(id.as_bytes()))
}

fn binding(send: &str) -> String {
    format!("imported-result:{send}")
}

pub(super) fn pending(daemon: &Daemon, arc: &ArcStore) -> Result<Vec<Pending>, String> {
    let imported = arc
        .migration_receipt("old-asks-on-cards")
        .map_err(|e| e.to_string())?;
    if !imported.is_some_and(|r| r["done"] == true) {
        return Ok(Vec::new());
    }
    let desks = DeskRoots::read(daemon.bundle().root());
    if desks.partial {
        return Err("Cannot verify the card's desk. Check the desk paths in agent.json.".into());
    }
    let mut pending = Vec::new();
    for ask in arc.list(KIND_OBLIGATIONS).map_err(|e| e.to_string())? {
        if ask.body["status"] != "kept" || ask.body["told"] != false {
            continue;
        }
        // Only a card the original record itself names can qualify without a
        // separate placement receipt. A mention in some other file cannot bind it.
        let Some(by) = ask.body["keptBy"].as_str() else {
            continue;
        };
        if arc
            .get_record(ouro_arc::KIND_OBLIGATIONS_INNER, &ask.id)
            .map_err(|e| e.to_string())?
            .is_some()
        {
            continue;
        }
        let card = by.split('#').next().unwrap_or_default();
        let valid = |s: &str| {
            s.starts_with(|c: char| c.is_ascii_alphanumeric())
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        };
        if !card
            .split_once('/')
            .is_some_and(|(a, b)| valid(a) && valid(b))
        {
            continue;
        }
        let mut files = desks
            .roots
            .iter()
            .map(|(_, root)| root.join(card).join("task.md"))
            .filter(|file| file.is_file());
        let Some(file) = files.next() else { continue };
        if files.next().is_some() {
            continue;
        }
        let key = key(&ask.id);
        let report = Pending {
            key,
            id: ask.id,
            file,
        };
        if report.open()? {
            pending.push(report);
        }
    }
    Ok(pending)
}

impl Pending {
    fn open(&self) -> Result<bool, String> {
        let text = std::fs::read_to_string(&self.file).map_err(|e| e.to_string())?;
        Ok(pending_row(&text, &self.id))
    }

    pub(super) fn tell(&self, daemon: &Daemon, arc: &ArcStore, host: &Host) -> Result<(), String> {
        let Some(report) = Report::read(daemon, arc, host, &self.id).map_err(|e| e.to_string())?
        else {
            return Err(
                "No verified result or original chat. Check the ask before reporting it.".into(),
            );
        };
        if !self.open()? {
            return Ok(());
        }
        match report.receipt(arc).map_err(|e| e.to_string())? {
            Delivery::Confirmed => return Ok(()),
            Delivery::Uncertain => {
                return Err("Check the original chat. Do not send the result again.".into());
            }
            Delivery::Refused => {
                return Err("The service refused this report. Check the original send.".into());
            }
            Delivery::Unsent => {}
        }
        if !host.is_connected(&report.sense) || daemon.is_paused() {
            return Err("The original chat is not available. Leave its reply pending.".into());
        }
        if report.possibly_sent(arc).map_err(|e| e.to_string())? {
            return Err(
                "This result may already be in the chat. Check it before reporting again.".into(),
            );
        }
        arc.bind_send(&binding(&self.key), &self.key)
            .map_err(|e| e.to_string())?;
        daemon.outbound_recorder("a finished request").send(
            host,
            &report.sense,
            &report.chat,
            &report.text,
            &self.key,
            None,
        )?;
        if report.receipt(arc).map_err(|e| e.to_string())? != Delivery::Confirmed {
            return Err("Delivery is uncertain. Check the original chat; do not resend.".into());
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Delivery {
    Unsent,
    Uncertain,
    Refused,
    Confirmed,
}

struct Report {
    key: String,
    sense: String,
    transport: String,
    chat: String,
    text: String,
    asked_at: u64,
}

impl Report {
    fn read(
        daemon: &Daemon,
        arc: &ArcStore,
        host: &Host,
        id: &str,
    ) -> ouro_arc::Result<Option<Self>> {
        let Some(ask) = arc.get_record(KIND_OBLIGATIONS, id)? else {
            return Ok(None);
        };
        let body = &ask.body;
        if body["status"] != "kept" || body["told"] != false {
            return Ok(None);
        }
        let source = arc.record_source(KIND_OBLIGATIONS, id)?;
        let (Place::Chat(session), Some(person), Some(home), Some(at)) =
            (source.place, source.said_by, source.machine, source.at_ms)
        else {
            return Ok(None);
        };
        let local = daemon
            .machine
            .clone()
            .or_else(|| ouro_core::turn::local_machine_id().ok());
        if home.is_empty()
            || local.as_ref() != Some(&home)
            || person.trim().is_empty()
            || arc.machine().as_ref() != Some(&home)
            || body["origin"]["friendId"] != person
            || daemon.is_session_taken(&session)
        {
            return Ok(None);
        }
        let Some((transport, chat)) = session.split_once(':') else {
            return Ok(None);
        };
        if !matches!(transport, "teams" | "imessage" | "telegram")
            || chat.trim().is_empty()
            || chat.contains('#')
        {
            return Ok(None);
        }
        // A quoted ask can have been recorded in a different session. Require the
        // original inbound on this copy, including the sense that received it.
        let Some(original) = Self::original(arc, transport, chat, at)? else {
            return Ok(None);
        };
        let (Some(sense), Some(sender)) = (original["sense"].as_str(), original["sender"].as_str())
        else {
            return Ok(None);
        };
        let meta = &original["meta"];
        let tenant = meta["tenant_id"].as_str().or(meta["tenantId"].as_str());
        let directory = BundleFriends::new(daemon.bundle().root());
        let Some((current_sense, current)) = host.asked_by(&session, None, Trust::Acquaintance)
        else {
            return Ok(None);
        };
        let latest = &current.transport_meta;
        let current_tenant = latest["tenant_id"].as_str().or(latest["tenantId"].as_str());
        if sender.trim().is_empty()
            || sense.trim().is_empty()
            || !direct(transport, meta, sender)
            || !direct(transport, latest, sender)
            || current_sense != sense
            || current.transport != transport
            || current.conversation_id != chat
            || current.sender_external_id != sender
            || current_tenant != source.tenant.as_deref()
            || tenant != source.tenant.as_deref()
            || host.goes_to(sense, chat) != (transport.into(), chat.into())
        {
            return Ok(None);
        }
        let friends = directory.records();
        let mut owners = friends.iter().filter(|friend| {
            friend
                .external_ids
                .iter()
                .any(|external| external.matches(transport, sender, tenant))
        });
        let Some(friend) = owners.next() else {
            return Ok(None);
        };
        if owners.next().is_some()
            || friend.id != person
            || friend.kind.as_deref() == Some("agent")
            || friend.admission_state.as_deref() != Some("active")
            || friend.standing() == Trust::Stranger
        {
            return Ok(None);
        }
        // Work notes and task evidence aren't a message to the person.
        let Some(result) = body["resolution"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        let text = ouro_core::redact::hide_link_keys(&daemon.redactor().redact(result));
        if text != result {
            return Ok(None);
        }
        Ok(Some(Self {
            key: key(id),
            sense: sense.into(),
            transport: transport.into(),
            chat: chat.into(),
            text,
            asked_at: at,
        }))
    }

    /// The journal entry that supplied the words, not the session that saved them.
    fn original(
        arc: &ArcStore,
        transport: &str,
        chat: &str,
        at: u64,
    ) -> ouro_arc::Result<Option<serde_json::Value>> {
        let original = arc.find_payload(
            "SELECT json_object('count', count(*), 'sense', json_extract(payload, '$.sense_id'),
                                'sender', json_extract(payload, '$.params.sender_external_id'),
                                'meta', json_extract(payload, '$.params.transport_meta'))
             FROM inbound_journal i WHERE transport = ?1
             AND json_extract(payload, '$.params.transport') = ?1
             AND json_extract(payload, '$.params.conversation_id') = ?2
             AND received_at_ms = CAST(?3 AS INTEGER)
             AND json_extract(payload, '$.params.transport_meta.relay') IS NULL
             AND (?4 = '1' OR json_extract(payload, '$.params.thread_id') IS NULL)
             AND NOT EXISTS (SELECT 1 FROM control_flags
                 WHERE name = 'turn-refused:' || i.idempotency_key AND value = 1)",
            &[
                transport,
                chat,
                &at.to_string(),
                if ouro_arc::UNIFIED_THREAD_TRANSPORTS.contains(&transport) {
                    "1"
                } else {
                    "0"
                },
            ],
        )?;
        Ok(original.filter(|p| p["count"] == 1))
    }

    /// A matching send under another key is a reason to check, never a receipt
    /// for this ask. Older versions could finish a job without naming its send.
    fn possibly_sent(&self, arc: &ArcStore) -> ouro_arc::Result<bool> {
        let prior = arc.find_payload(
            "SELECT json_group_array(j.idempotency_key)
             FROM side_effect_journal j JOIN side_effect_payloads p
             USING (idempotency_key) WHERE j.action = 'sense.outbound'
             AND j.attempted_at_ms >= CAST(?1 AS INTEGER)
             AND json_extract(p.payload, '$.transport') = ?2
             AND json_extract(p.payload, '$.conversation_id') = ?3
             AND json_extract(p.payload, '$.text') = ?4",
            &[
                &self.asked_at.to_string(),
                &self.transport,
                &self.chat,
                &self.text,
            ],
        )?;
        let keys: Vec<String> = serde_json::from_value(prior.unwrap_or_default())?;
        for key in keys {
            // The Control API also accepts caller-chosen keys. Only an actual
            // report binding distinguishes equal results for different asks.
            if key != self.key && arc.bound_send(&binding(&key))?.as_ref() == Some(&key) {
                continue;
            }
            if !arc.send_never_left(&key)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A send with no trustworthy receipt is still an attempt, never an invitation
    /// to send again. The chat and result must match the same ask's journal row.
    fn receipt(&self, arc: &ArcStore) -> ouro_arc::Result<Delivery> {
        let (record, payload) = arc.get_side_effect_and_payload(&self.key)?;
        let Some(record) = record else {
            return Ok(if payload.is_some() {
                Delivery::Uncertain
            } else {
                Delivery::Unsent
            });
        };
        let sent = payload.is_some_and(|stored| {
            let p = stored.payload;
            p["idempotency_key"] == self.key
                && p["transport"] == self.transport
                && p["conversation_id"] == self.chat
                && p["text"] == self.text
                && p["kind"] == "message"
                && p["thread_id"].is_null()
                && p["in_reply_to"].is_null()
        });
        if !sent
            || record.action != "sense.outbound"
            || arc.bound_send(&binding(&self.key))?.as_ref() != Some(&self.key)
        {
            return Ok(Delivery::Uncertain);
        }
        if record.status == SideEffectStatus::Cleared && arc.send_never_left(&self.key)? {
            return Ok(Delivery::Refused);
        }
        let confirmed = record.receipt.is_some_and(|r| {
            r["delivered_at"].as_u64().is_some_and(|at| at > 0)
                && r["external_message_id"]
                    .as_str()
                    .is_some_and(|id| !id.trim().is_empty() && !id.starts_with("ouro:"))
        });
        Ok(if record.status == SideEffectStatus::Receipt && confirmed {
            Delivery::Confirmed
        } else {
            Delivery::Uncertain
        })
    }
}

fn direct(transport: &str, meta: &serde_json::Value, sender: &str) -> bool {
    if meta["is_group"] == true
        || !meta["chat_name"].is_null()
        || meta["participant_count"].as_u64().is_some_and(|n| n > 1)
    {
        return false;
    }
    if !meta["participants"].is_null() {
        let Some(people) = meta["participants"].as_array() else {
            return false;
        };
        if !people.is_empty()
            && !(transport == "imessage"
                && people.len() == 1
                && people[0]
                    .as_str()
                    .is_some_and(|p| ouro_sense_host::friends::same_address(p, sender)))
        {
            return false;
        }
    }
    match transport {
        "teams" if !meta["conversation_type"].is_null() => meta["conversation_type"] == "personal",
        "telegram" if !meta["chat_type"].is_null() => meta["chat_type"] == "private",
        _ => meta["is_group"] == false,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_group_metadata_rules_out_a_conflicting_direct_flag() {
        for (transport, meta) in [
            (
                "teams",
                json!({"is_group":false,"conversation_type":"groupChat"}),
            ),
            (
                "telegram",
                json!({"is_group":false,"chat_type":"supergroup"}),
            ),
        ] {
            assert!(!direct(transport, &meta, "sender"));
        }
    }

    #[test]
    fn a_direct_imessage_can_have_an_empty_participant_list() {
        assert!(direct(
            "imessage",
            &json!({"is_group":false,"participants":[]}),
            "nora@example.org"
        ));
    }

    #[test]
    fn an_inline_reply_belongs_only_to_a_transport_with_one_session_per_chat() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        for transport in ["imessage", "teams"] {
            let payload = json!({"sense_id":transport,"params":{
                "transport":transport,"conversation_id":"blue","thread_id":"inline",
                "sender_external_id":"nora@example.org","transport_meta":{"is_group":false}
            }});
            arc.record_inbound(
                &ouro_arc::InboundEvent {
                    transport,
                    idempotency_key: transport,
                    payload: &payload,
                },
                101,
            )
            .unwrap();
            let found = Report::original(&arc, transport, "blue", 101).unwrap();
            assert_eq!(found.is_some(), transport == "imessage");
        }
    }

    fn example() -> Report {
        Report {
            key: key("one"),
            transport: "teams".into(),
            sense: "teams".into(),
            chat: "blue".into(),
            text: "The tram costs two euros.".into(),
            asked_at: 100,
        }
    }

    fn attempt(arc: &ArcStore, key: &str, chat: &str) {
        let attempt = ouro_arc::SideEffectAttempt {
            idempotency_key: key,
            action: "sense.outbound",
            digest: "earlier",
            supports_idempotency: false,
            can_reconcile: false,
        };
        let payload = json!({
            "transport":"teams", "conversation_id":chat, "text":example().text,
            "idempotency_key":key, "kind":"message"
        });
        arc.begin_side_effect_with_payload(&attempt, &payload, None, 101)
            .unwrap();
    }

    #[test]
    fn a_cleared_send_without_proof_it_never_left_is_still_uncertain() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        attempt(&arc, "earlier", "blue");
        arc.clear_side_effect("earlier", 102).unwrap();
        assert!(!arc.send_never_left("earlier").unwrap());
        assert!(example().possibly_sent(&arc).unwrap());
    }

    #[test]
    fn a_caller_chosen_key_cannot_identify_a_different_ask() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        attempt(&arc, "card-report:manual", "blue");
        assert!(example().possibly_sent(&arc).unwrap());
    }

    #[test]
    fn restart_checks_the_payload_and_distinguishes_a_refusal_from_confirmation() {
        for refused in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let arc = ArcStore::open_bundle(dir.path()).unwrap();
            let report = example();
            arc.bind_send(&binding(&report.key), &report.key).unwrap();
            attempt(&arc, &report.key, if refused { "blue" } else { "red" });
            if refused {
                arc.record_failed_send(&report.key, Some(1), "refused", 102)
                    .unwrap();
            } else {
                let receipt = json!({"external_message_id":"1", "delivered_at":102});
                arc.record_receipt(&report.key, &receipt, 102).unwrap();
            }
            drop(arc);
            let reopened = ArcStore::open_bundle(dir.path()).unwrap();
            let expected = if refused {
                Delivery::Refused
            } else {
                Delivery::Uncertain
            };
            assert_eq!(report.receipt(&reopened).unwrap(), expected);
        }
    }
}
