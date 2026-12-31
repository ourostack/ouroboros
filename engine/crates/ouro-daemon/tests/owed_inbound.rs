//! A group that goes unanswered while every turn in it fails, end to end through the daemon.
//!
//! From 15:00 every turn in the group failed on its stored history, so Juno's messages went
//! unanswered. The fix was installed at 17:00, but nothing raised the failed messages again,
//! and they waited for hours until someone wrote by hand. Now: the owner's own turns are told
//! the group owes an answer, and when the daemon starts on the fixed build the group gets its
//! answer with no new message from anyone.

use ouro_arc::OWED_REPLAY_PREFIX;
use ouro_core::{
    CancelToken, Clock, ContentBlock as Block, ManualClock, Message, ModelError, ModelEvent,
    ModelExecutor, ModelRequest, ModelStream, StopReason,
};
use ouro_daemon::{Daemon, DaemonTurnRunner, ensure_sense_token, host_config_from_daemon};
use ouro_mind::LaneName;
use ouro_sense_host::friends::BundleFriends;
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, ContentBlock, DeliveryReceipt, InboundParams, NullSink,
    OutboundParams, RpcError, SenseClient, SenseHandler, code,
};
use serde_json::{Value, json};
use sha2::Digest;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(30);
/// 2026-12-20T15:00:00Z.
const T15: u64 = 1_797_778_800_000;
const HOUR: u64 = 60 * 60 * 1000;
const THEO: &str = "+15550100100";
const JUNO: &str = "+15550100200";
const GROUP: &str = "chat-book-club";
const THEO_CHAT: &str = "chat-theo";
const POISON: &str = "POISONED-STORED-ITEM";
const NOTE: &str = "On it, one moment.";
const ANSWER: &str = "Sorry Juno, I'm here now: yes, Thursday works for the reading list.";

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A bundle owned by Theo, with Juno as a friend, both on iMessage, and the group's stored
/// history carrying the item every turn there is refused on.
fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("slugger.ouro");
    write(
        &root,
        "agent.json",
        &json!({
            "name": "slugger",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}},
        })
        .to_string(),
    );
    write(&root, "psyche/SOUL.md", "Answer people.");
    write(
        &root,
        "friends/friend-theo.json",
        &json!({
            "id": "friend-theo", "name": "Theo", "kind": "human", "trustLevel": "family",
            "externalIds": [
                {"provider": "imessage", "externalId": THEO},
                {"provider": "local", "externalId": "theo"},
            ],
        })
        .to_string(),
    );
    write(
        &root,
        "friends/friend-juno.json",
        &json!({
            "id": "friend-juno", "name": "Juno", "kind": "human", "trustLevel": "friend",
            "externalIds": [{"provider": "imessage", "externalId": JUNO}],
        })
        .to_string(),
    );
    let history = vec![
        Message::user_text("Welcome to Book club"),
        Message::assistant_text(POISON),
    ];
    // The daemon's file name for the session: unsafe characters to `_`, then a hash suffix.
    let session = format!("imessage:{GROUP}");
    let hash: String = sha2::Sha256::digest(session.as_bytes())[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    write(
        &root,
        &format!(
            "state/sessions/{}-{hash}.history.json",
            session.replace(':', "_")
        ),
        &serde_json::to_string(&history).unwrap(),
    );
    root
}

/// What a model saw, as one string to search.
fn seen(req: &ModelRequest) -> String {
    serde_json::to_string(&req.messages).unwrap()
}

/// The provider, as each build meets it.
struct Provider {
    fixed: bool,
    /// What this build sends the group with `send_message` before anything else.
    sends: Option<&'static str>,
    requests: Mutex<Vec<String>>,
}

impl ModelExecutor for Provider {
    fn complete(&self, r: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let text = seen(r);
        self.requests.lock().unwrap().push(text.clone());
        // The broken build says it once. The fixed one says it whatever it is shown.
        let results = (r.messages.last().iter().flat_map(|m| &m.content))
            .any(|b| matches!(b, Block::ToolResult { .. }));
        let done = |words: &str| match self.fixed {
            true => results,
            false => text.contains(words),
        };
        if let Some(words) = self.sends.filter(|words| !done(words)) {
            let note = json!({"sense": "imessage", "conversation_id": GROUP, "text": words});
            return Ok(Box::new(
                vec![
                    Ok(ModelEvent::Block(Block::tool_use(
                        "note",
                        "send_message",
                        note,
                    ))),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ]
                .into_iter(),
            ));
        }
        // The broken build gets nothing through in the group: the poisoned history is refused,
        // and (as before #2763) so is anything it tries instead.
        if !self.fixed && (text.contains(POISON) || text.contains("chat: group (Book club)")) {
            return Err(ModelError::InvalidRequest(
                "HTTP 400: messages.1.content.0: text content blocks must be non-empty".into(),
            ));
        }
        let answer = if text.contains("[harness: owed]") {
            ANSWER
        } else {
            "ok"
        };
        Ok(Box::new(
            vec![
                Ok(ModelEvent::TextDelta(answer.into())),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ]
            .into_iter(),
        ))
    }
}

#[derive(Default)]
struct Outbox {
    /// Whether iMessage never says that a message arrived.
    unconfirmed: std::sync::atomic::AtomicBool,
    sent: Mutex<Vec<(String, String)>>,
    /// Runs before the next send, which is then refused as by a paused sense.
    pauses: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    refused: AtomicUsize,
}

impl SenseHandler for Outbox {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let pauses = self.pauses.lock().unwrap().take();
        if let Some(pauses) = pauses {
            pauses();
            self.refused.fetch_add(1, Ordering::SeqCst);
            return Err(RpcError::paused("sense is paused"));
        }
        let mut sent = self.sent.lock().unwrap();
        sent.push((p.conversation_id, p.text));
        Ok(DeliveryReceipt {
            external_message_id: format!("imsg-{}", sent.len()),
            delivered_at: match self.unconfirmed.load(std::sync::atomic::Ordering::SeqCst) {
                true => ouro_sense_sdk::DELIVERY_UNCONFIRMED,
                false => 1_000,
            },
            other_message_ids: vec![],
        })
    }

    /// As the iMessage sense answers for a send it refused while paused: it kept no record of it.
    fn recover_outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Err(RpcError::new(
            code::UNCONFIRMED,
            "no local record of the interrupted send",
        ))
    }
}

impl Outbox {
    fn to(&self, conversation: &str) -> Vec<String> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(c, _)| c == conversation)
            .map(|(_, t)| t.clone())
            .collect()
    }
}

/// The daemon on `build`, at `now_ms`, with its iMessage sense connected.
struct Running {
    daemon: Arc<Daemon>,
    host: Host,
    plugin: SenseClient,
    outbox: Arc<Outbox>,
    provider: Arc<Provider>,
    clock: Arc<ManualClock>,
}

fn start(root: &Path, build: &str, fixed: bool, now_ms: u64) -> Running {
    start_with(root, build, fixed, None, Arc::default(), now_ms)
}

fn start_with(
    root: &Path,
    build: &str,
    fixed: bool,
    sends: Option<&'static str>,
    outbox: Arc<Outbox>,
    now_ms: u64,
) -> Running {
    let clock = Arc::new(ManualClock::new(now_ms));
    let daemon = Arc::new(
        Daemon::open(root)
            .unwrap()
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>),
    );
    let provider = Arc::new(Provider {
        fixed,
        sends,
        requests: Mutex::default(),
    });
    // As `build_sense_host` builds it, on the build named.
    let mut config = host_config_from_daemon(&daemon, vec![]);
    config.build = build.into();
    // The clock jumps by hours here, so the host's own thread would try again whenever it ticked.
    config.outage_replay.tick = None;
    let host = Host::new(HostParts {
        config,
        store: daemon.arc_store().unwrap(),
        friends: Arc::new(BundleFriends::new(root)),
        runner: Arc::new(DaemonTurnRunner::new(
            Arc::clone(&daemon),
            Arc::clone(&provider) as Arc<dyn ModelExecutor>,
            LaneName::Outward,
        )),
        clock: daemon.clock(),
        telemetry: Arc::new(ouro_core::telemetry::MemorySink::default()),
    });
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(root, "imessage").unwrap();
    let h = host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        let h = h.clone();
        std::thread::spawn(move || h.serve_connection(host_end));
        Ok(plugin_end)
    };
    let plugin = SenseClient::start(
        ClientConfig::new("imessage", &token, Capabilities::default()),
        Arc::new(connector),
        Arc::clone(&outbox) as Arc<dyn SenseHandler>,
        Arc::new(NullSink),
    );
    assert!(plugin.wait_connected(WAIT));
    Running {
        daemon,
        host,
        plugin,
        outbox,
        provider,
        clock,
    }
}

impl Running {
    fn writes(&self, conversation: &str, from: &str, key: &str, text: &str) {
        let group = conversation == GROUP;
        let ack = self
            .plugin
            .send_inbound(&InboundParams {
                idempotency_key: key.into(),
                transport: "imessage".into(),
                conversation_id: conversation.into(),
                thread_id: None,
                sender_external_id: from.into(),
                sent_at: 1_000,
                content_blocks: vec![ContentBlock::Text { text: text.into() }],
                attachments: Vec::new(),
                transport_meta: if group {
                    json!({
                        "is_group": true,
                        "chat_name": "Book club",
                        "participants": [THEO, JUNO],
                    })
                } else {
                    Value::Null
                },
            })
            .unwrap();
        assert!(ack.accepted && !ack.duplicate, "{ack:?}");
        assert!(self.host.wait_idle(WAIT));
    }

    fn stop(self) {
        self.plugin.shutdown();
        self.host.shutdown();
        self.daemon.detach_sense_host();
    }

    fn requests(&self) -> Vec<String> {
        self.provider.requests.lock().unwrap().clone()
    }
}

fn wait_for(what: &str, cond: impl Fn() -> bool) {
    let end = Instant::now() + WAIT;
    while Instant::now() < end {
        if cond() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn the_group_is_answered_once_the_fixed_build_starts_with_no_new_message() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());

    // 15:00 on the broken build: Juno writes twice in the group and nothing gets through.
    let d = start(&root, "broken", false, T15);
    d.writes(THEO_CHAT, THEO, "a1", "hi");
    d.writes(
        GROUP,
        JUNO,
        "e1",
        "Can you look at the reading list before Thursday?",
    );
    d.clock.advance(5 * 60 * 1000);
    d.writes(GROUP, JUNO, "e2", "Slugger?");
    assert!(d.outbox.to(GROUP).is_empty(), "nothing reached the group");
    assert!(
        d.requests().iter().any(|r| r.contains(POISON)),
        "the group's turns ran on its poisoned history"
    );

    // 16:00: Theo writes. Their turn is told the group still owes an answer.
    d.clock.advance(HOUR - 5 * 60 * 1000);
    d.writes(THEO_CHAT, THEO, "a2", "anything I should know?");
    let theo_turn = (d.requests().into_iter())
        .find(|r| r.contains("anything I should know?"))
        .unwrap();
    for part in [
        "owed answers",
        "\\\"Book club\\\" (imessage): 2 unanswered message(s), the oldest 60 min ago",
    ] {
        assert!(
            theo_turn.contains(part),
            "{part:?} missing from {theo_turn}"
        );
    }
    d.stop();

    // 17:00: the fixed build is installed and the daemon restarts. No one writes.
    let d = start(&root, "fixed", true, T15 + 2 * HOUR);
    wait_for("the group answered", || d.outbox.to(GROUP).len() == 1);
    assert!(d.host.wait_idle(WAIT));
    assert_eq!(d.outbox.to(GROUP), [ANSWER]);
    let owed_turn = d
        .requests()
        .into_iter()
        .find(|r| r.contains("[harness: owed]"))
        .unwrap();
    for part in [
        "Can you look at the reading list before Thursday?",
        "Slugger?",
        "Answering is the default.",
        POISON,
    ] {
        assert!(
            owed_turn.contains(part),
            "{part:?} missing from {owed_turn}"
        );
    }
    let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
    assert!(
        store.owed_inbound(0).unwrap().is_empty(),
        "nothing owed now"
    );
    let replays = store
        .query_readonly(
            &format!(
                "SELECT count(*) AS n FROM inbound_journal WHERE substr(idempotency_key, 1, 5) = '{OWED_REPLAY_PREFIX}'"
            ),
            ouro_arc::QueryOptions {
                max_rows: 1,
                max_bytes: ouro_arc::DEFAULT_QUERY_MAX_BYTES,
            },
        )
        .unwrap();
    assert_eq!(replays.rows[0]["n"], 1, "one turn answered the chat");

    // Theo's next turn has nothing owed to hear about.
    d.clock.advance(HOUR);
    d.writes(THEO_CHAT, THEO, "a3", "and now?");
    let last = d.requests().last().unwrap().clone();
    let this_turn = last.rsplit("time_utc:").next().unwrap();
    assert!(!this_turn.contains("owed answers"), "{this_turn}");
    d.stop();
}

/// A try sent something with `send_message` and then failed. The next build is shown those words,
/// and whether they are known to have arrived, and gives the answer. Here the model says its answer
/// whatever it is shown, and one that may be there already isn't sent a second time.
#[test]
fn what_a_failed_try_sent_is_shown_to_the_next_build() {
    for (sent, unconfirmed, on_replay) in [
        (NOTE, false, false),
        (NOTE, true, false),
        (NOTE, false, true),
        (ANSWER, false, false),
        (ANSWER, true, false),
        (ANSWER, true, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let mut now = T15;
        if on_replay {
            let d = start(&root, "older", false, now);
            d.writes(GROUP, JUNO, "e1", "Does Thursday work?");
            assert!(d.outbox.to(GROUP).is_empty());
            d.stop();
            now += HOUR;
        }
        let outbox = Arc::new(Outbox::default());
        let lost = &outbox.unconfirmed;
        lost.store(unconfirmed, std::sync::atomic::Ordering::SeqCst);
        let d = start_with(&root, "broken", false, Some(sent), outbox, now);
        if !on_replay {
            d.writes(GROUP, JUNO, "e1", "Does Thursday work?");
        }
        wait_for("something sent", || !d.outbox.to(GROUP).is_empty());
        assert!(d.host.wait_idle(WAIT));
        assert_eq!(d.outbox.to(GROUP), [sent]);
        d.stop();

        let d = start(&root, "fixed", true, now + HOUR);
        let owed_turn = || {
            let mut requests = d.requests().into_iter();
            requests.find(|r| r.contains("[harness: owed]"))
        };
        wait_for("another try", || owed_turn().is_some());
        assert!(d.host.wait_idle(WAIT));
        let again = d.outbox.to(GROUP);
        match sent {
            NOTE => assert_eq!(again, [ANSWER]),
            _ => assert!(again.is_empty(), "said twice: {again:?}"),
        }
        // Repeating what it had sent isn't choosing silence: that may have been only a promise.
        let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
        let owed = store.owed_inbound(0).unwrap().len();
        assert_eq!(owed, usize::from(sent == ANSWER));
        let brief = owed_turn().unwrap();
        let shown = format!("before it failed: \\\"{sent}\\\"");
        assert!(brief.contains(&shown), "{brief}");
        let doubt = format!("{shown} (it may not have arrived");
        assert_eq!(brief.contains(&doubt), unconfirmed, "{brief}");
        assert_eq!(brief.contains("Do not resend"), unconfirmed, "{brief}");
        d.stop();
    }
}

/// The next build is shown that its whole answer arrived, and still sends it with `send_message`.
/// The person gets it once.
#[test]
fn an_answer_that_arrived_is_not_sent_again_with_the_tool() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let d = start_with(&root, "broken", false, Some(ANSWER), Arc::default(), T15);
    d.writes(GROUP, JUNO, "e1", "Does Thursday work?");
    assert_eq!(d.outbox.to(GROUP), [ANSWER]);
    d.stop();

    let now = T15 + HOUR;
    let d = start_with(&root, "fixed", true, Some(ANSWER), Arc::default(), now);
    let refused = || {
        let mut requests = d.requests().into_iter();
        requests.any(|r| r.contains("your earlier try at this message already sent these words"))
    };
    wait_for("the tool's answer", refused);
    assert!(d.host.wait_idle(WAIT));
    assert!(d.outbox.to(GROUP).is_empty(), "said twice");
    d.stop();
}

#[test]
fn resuming_one_sense_answers_the_messages_its_pause_held() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let d = start(&root, "broken", false, T15);
    d.writes(GROUP, JUNO, "e1", "Slugger?");
    d.daemon.set_sense_paused("imessage", true).unwrap();
    d.stop();

    let d = start(&root, "fixed", true, T15 + HOUR);
    assert!(d.host.wait_idle(WAIT));
    assert!(d.outbox.to(GROUP).is_empty(), "held while paused");
    let resume = json!({"senseId": "imessage", "paused": false});
    let (host, model) = (Some(&d.host), d.provider.as_ref());
    d.daemon
        .execute_action("set_sense_paused", &resume, host, model, LaneName::Outward)
        .unwrap();
    assert!(d.host.wait_idle(WAIT));
    assert_eq!(d.outbox.to(GROUP), [ANSWER]);
    d.stop();
}

#[test]
fn a_reply_a_second_pause_refused_goes_out_once() {
    // The second pause lasts, or the sense only heard of the resume after the host did.
    for pauses_again in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let d = start(&root, "broken", false, T15);
        d.writes(GROUP, JUNO, "e1", "Slugger?");
        d.daemon.set_sense_paused("imessage", true).unwrap();
        d.stop();

        let d = start(&root, "fixed", true, T15 + HOUR);
        assert!(d.host.wait_idle(WAIT));
        let daemon = Arc::downgrade(&d.daemon);
        *d.outbox.pauses.lock().unwrap() = Some(Box::new(move || {
            if pauses_again {
                let daemon = daemon.upgrade().unwrap();
                daemon.set_sense_paused("imessage", true).unwrap();
            }
        }));
        let resume = || {
            let resume = json!({"senseId": "imessage", "paused": false});
            let (host, model) = (Some(&d.host), d.provider.as_ref());
            d.daemon
                .execute_action("set_sense_paused", &resume, host, model, LaneName::Outward)
                .unwrap();
        };
        resume();
        wait_for("the refusal", || {
            d.outbox.refused.load(Ordering::SeqCst) == 1
        });
        assert!(d.host.wait_idle(WAIT));
        if pauses_again {
            assert!(d.outbox.to(GROUP).is_empty(), "held by the second pause");
            resume();
            // What the host's own thread does at its next tick, which `start` turns off.
            assert_eq!(d.host.poll_outage_replays(), 1);
        }
        wait_for("the group answered", || !d.outbox.to(GROUP).is_empty());
        assert!(d.host.wait_idle(WAIT));
        resume();
        assert!(d.host.wait_idle(WAIT));
        assert_eq!(d.outbox.to(GROUP), [ANSWER]);
        let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
        assert!(store.owed_inbound(0).unwrap().is_empty());
        let wrote = d.requests();
        let wrote = wrote.iter().filter(|r| r.contains("[harness: owed]"));
        assert_eq!(wrote.count(), 1, "the reply was written once");
        d.stop();
    }
}
