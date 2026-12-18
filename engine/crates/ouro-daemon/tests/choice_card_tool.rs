//! `send_choice_card` asks a person to pick one of a few options, over a real sense host with
//! plugins connected to it: Teams draws the card with buttons, iMessage gets its numbered text
//! form. The card's summary is written into the conversation it went to, and the reply that
//! picks an option reaches that conversation's turn after a line saying what was picked, once.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_core::{
    CancelToken, ContentBlock, Effect, ManualClock, ModelError, ModelExecutor, ModelRequest,
    ModelStream, Role, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_sense_host::compose::read_choice;
use ouro_sense_host::host::{CHOICE_OPEN_MS, Host};
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, ContentBlock as SenseBlock, DeliveryReceipt, InboundParams,
    NullSink, OutboundParams, RpcError, SenseClient, SenseHandler,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(20);
const START_MS: u64 = 1_700_000_000_000;
const SAM_PHONE: &str = "+15550100001";
const SAM_TEAMS: &str = "29:sam-rivera";

/// The card most tests send, as iMessage shows it.
const CARD_TEXT: &str = "Q1 \u{b7} Which name ships?\nPick before Friday.\nOptions (from Ouro):\n1 Orca \u{2014} Ship as Orca.\n2 Ouro \u{2014} Ship as Ouro.\nReply \"Q1 1\" or \"Q1 2\".";

/// The same card as the conversation's history keeps it.
const CARD_RECORD: &str = "[you sent this via send_choice_card] choice card Q1 \u{b7} Which name ships?\nPick before Friday.\n1 Orca (id \"orca\") \u{2014} Ship as Orca.\n2 Ouro (id \"ouro\") \u{2014} Ship as Ouro.";

fn write_file(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("companion.ouro");
    write_file(&root, ".gitignore", "state/\n");
    write_file(
        &root,
        "agent.json",
        &json!({
            "name": "companion",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {
                "cli": {"enabled": true},
                "imessage": {"enabled": true},
                "teams": {"enabled": true},
            },
        })
        .to_string(),
    );
    write_file(&root, "psyche/SOUL.md", "Helpful, truthful, reversible.");
    write_file(
        &root,
        "friends/friend-sam.json",
        &json!({
            "id": "friend-sam",
            "name": "Sam Rivera",
            "trustLevel": "family",
            "externalIds": [
                {"provider": "imessage", "externalId": SAM_PHONE},
                {"provider": "teams", "externalId": SAM_TEAMS},
            ],
        })
        .to_string(),
    );
    root
}

/// A plugin's side: every message the host delivered through it.
struct Outbox {
    sense: &'static str,
    sent: Mutex<Vec<OutboundParams>>,
    arrived: Condvar,
}

impl Outbox {
    fn new(sense: &'static str) -> Arc<Self> {
        Arc::new(Self {
            sense,
            sent: Mutex::new(Vec::new()),
            arrived: Condvar::new(),
        })
    }

    fn sent(&self) -> Vec<OutboundParams> {
        self.sent.lock().unwrap().clone()
    }

    fn wait_for(&self, count: usize) -> Vec<OutboundParams> {
        let sent = self.sent.lock().unwrap();
        let (sent, waited) = self
            .arrived
            .wait_timeout_while(sent, WAIT, |sent| sent.len() < count)
            .unwrap();
        assert!(
            !waited.timed_out(),
            "waited for {count} deliveries through {}, got {sent:?}",
            self.sense
        );
        sent.clone()
    }
}

impl SenseHandler for Outbox {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let mut sent = self.sent.lock().unwrap();
        sent.push(params);
        let external_message_id = format!("{}-{}", self.sense, sent.len());
        self.arrived.notify_all();
        Ok(DeliveryReceipt {
            external_message_id,
            delivered_at: 1_000,
        })
    }
}

/// The synthetic model, keeping every tool result it is shown, as `(content, is_error)`.
#[derive(Default)]
struct SeeingModel {
    results: Mutex<Vec<(String, bool)>>,
}

impl ModelExecutor for SeeingModel {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if let Some(last) = request.messages.last()
            && last.role == Role::User
        {
            for block in &last.content {
                if let ContentBlock::ToolResult {
                    content, is_error, ..
                } = block
                {
                    self.results
                        .lock()
                        .unwrap()
                        .push((content.clone(), *is_error));
                }
            }
        }
        SyntheticModel.complete(request, cancel)
    }
}

/// A consequential tool, so a person's turn stops for their approval; counts the times it ran.
struct WireMoney(Arc<AtomicUsize>);

impl ToolExecutor for WireMoney {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("wire_money", "Send money.", json!({"type": "object"}))
                .with_effect(Effect::Consequential, true),
        ]
    }

    fn execute(&self, _: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        assert!(ctx.approved, "consequential tool ran without approval");
        self.0.fetch_add(1, Ordering::SeqCst);
        ToolOutcome::ok("sent")
    }
}

/// Connects a plugin for `sense` to `host` over an in-memory connection.
fn connect(
    host: &Host,
    sense: &str,
    token: &str,
    capabilities: Capabilities,
    outbox: Arc<Outbox>,
) -> SenseClient {
    let host = host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        let host = host.clone();
        std::thread::spawn(move || host.serve_connection(host_end));
        Ok(plugin_end)
    };
    let plugin = SenseClient::start(
        ClientConfig::new(sense, token, capabilities),
        Arc::new(connector),
        outbox,
        Arc::new(NullSink),
    );
    assert!(plugin.wait_connected(WAIT));
    plugin
}

/// A daemon whose sense host has an `imessage` plugin (text only) and a `teams` plugin (cards
/// with buttons) connected, on a clock the test moves.
struct World {
    _dir: tempfile::TempDir,
    daemon: Arc<Daemon>,
    model: Arc<SeeingModel>,
    clock: Arc<ManualClock>,
    imessage: Option<SenseClient>,
    teams: Option<SenseClient>,
    imessage_out: Arc<Outbox>,
    teams_out: Arc<Outbox>,
    wired: Arc<AtomicUsize>,
    keys: AtomicUsize,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let clock = Arc::new(ManualClock::new(START_MS));
        let wired = Arc::new(AtomicUsize::new(0));
        let daemon = Arc::new(
            Daemon::open(&root)
                .unwrap()
                .with_clock(clock.clone())
                .with_extra_tools(Arc::new(WireMoney(Arc::clone(&wired)))),
        );
        let model = Arc::new(SeeingModel::default());
        let executor: Arc<dyn ModelExecutor> = model.clone();
        let host =
            build_sense_host(Arc::clone(&daemon), executor, LaneName::Outward, vec![]).unwrap();
        daemon.attach_sense_host(host.clone());
        let imessage_out = Outbox::new("imessage");
        let teams_out = Outbox::new("teams");
        let (_, token) = ensure_sense_token(&root, "imessage").unwrap();
        let imessage = connect(
            &host,
            "imessage",
            &token,
            Capabilities::default(),
            Arc::clone(&imessage_out),
        );
        let (_, token) = ensure_sense_token(&root, "teams").unwrap();
        let teams = connect(
            &host,
            "teams",
            &token,
            Capabilities {
                composed_ui: true,
                ..Capabilities::default()
            },
            Arc::clone(&teams_out),
        );
        Self {
            _dir: dir,
            daemon,
            model,
            clock,
            imessage: Some(imessage),
            teams: Some(teams),
            imessage_out,
            teams_out,
            wired,
            keys: AtomicUsize::new(0),
        }
    }

    fn next_key(&self, what: &str) -> String {
        format!("{what}-{}", self.keys.fetch_add(1, Ordering::SeqCst))
    }

    fn outbox(&self, sense: &str) -> &Outbox {
        match sense {
            "imessage" => &self.imessage_out,
            "teams" => &self.teams_out,
            other => panic!("no {other} plugin"),
        }
    }

    /// Runs a turn in `session`, at `trust`, whose model calls `send_choice_card` with `call`,
    /// and returns the tool's result as `(content, is_error)`.
    fn call(&self, session: &str, trust: Trust, call: &Value) -> (String, bool) {
        let mut req = TurnRequest::new(session, &format!("/tool send_choice_card {call}"));
        req.trust = trust;
        req.inbound_key = Some(self.next_key("turn"));
        let executor: Arc<dyn ModelExecutor> = self.model.clone();
        let report = self.daemon.run_turn_arc(&req, executor).unwrap();
        assert_eq!(report.status, "completed", "{}", report.text);
        self.model.results.lock().unwrap().pop().unwrap()
    }

    /// Sends a card from the owner's `session`; returns the receipt.
    fn send(&self, session: &str, call: &Value) -> Value {
        let (content, is_error) = self.call(session, Trust::Family, call);
        assert!(!is_error, "{content}");
        serde_json::from_str(&content).unwrap_or_else(|e| panic!("receipt {content:?}: {e}"))
    }

    /// A card the tool refuses; returns why.
    fn refused(&self, trust: Trust, call: &Value) -> String {
        let (content, is_error) = self.call("desk", trust, call);
        assert!(is_error, "sent: {content}");
        content
    }

    /// Sam writes `text` in `conversation_id` through `sense`; returns the agent's reply there.
    fn reply(&self, sense: &str, conversation_id: &str, text: &str) -> String {
        let (plugin, sender) = match sense {
            "imessage" => (self.imessage.as_ref().unwrap(), SAM_PHONE),
            "teams" => (self.teams.as_ref().unwrap(), SAM_TEAMS),
            other => panic!("no {other} plugin"),
        };
        let outbox = self.outbox(sense);
        let before = outbox.sent().len();
        let ack = plugin
            .send_inbound(&InboundParams {
                idempotency_key: self.next_key("inbound"),
                transport: sense.into(),
                conversation_id: conversation_id.into(),
                thread_id: None,
                sender_external_id: sender.into(),
                sent_at: 1_000,
                content_blocks: vec![SenseBlock::Text { text: text.into() }],
                attachments: Vec::new(),
                transport_meta: Value::Null,
            })
            .unwrap();
        assert!(ack.accepted && !ack.duplicate, "{ack:?}");
        let reply = outbox.wait_for(before + 1)[before].clone();
        assert_eq!(reply.conversation_id, conversation_id);
        reply.text
    }

    /// The agent's messages in `session` that record a proactive send.
    fn records(&self, session: &str) -> Vec<String> {
        let conversation = self.daemon.read_conversation(session).unwrap();
        conversation["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "assistant")
            .filter_map(|m| m["text"].as_str())
            .filter(|text| text.starts_with("[you sent this via "))
            .map(str::to_string)
            .collect()
    }

    /// Loses `session`'s history, as when a turn dies before saving it.
    fn forget(&self, session: &str) {
        let root = self.daemon.bundle().root();
        let path = root
            .join("state")
            .join("sessions")
            .join(format!("{session}.history.json"));
        std::fs::remove_file(&path).unwrap();
        ouro_arc::ArcStore::open_bundle(root)
            .unwrap()
            .delete_session_history_blob(session)
            .unwrap();
    }
}

impl Drop for World {
    fn drop(&mut self) {
        for plugin in [self.imessage.take(), self.teams.take()]
            .into_iter()
            .flatten()
        {
            plugin.shutdown();
        }
    }
}

/// The "Which name ships?" card, to `conversation_id` through `sense`, with `extra` fields
/// laid over it.
fn card(sense: &str, conversation_id: &str, extra: Value) -> Value {
    let mut call = json!({
        "sense": sense,
        "conversation_id": conversation_id,
        "title": "Which name ships?",
        "prompt": "Pick before Friday.",
        "options": [
            {"id": "orca", "label": "Orca", "detail": "Ship as Orca."},
            {"id": "ouro", "label": "Ouro", "detail": "Ship as Ouro."},
        ],
    });
    for (key, value) in extra.as_object().unwrap() {
        call[key] = value.clone();
    }
    call
}

/// What the model was shown of a reply, as the synthetic model echoes it.
fn seen(text: &str) -> String {
    format!("synthetic reply: {text}")
}

fn picked(code: &str, line: &str) -> String {
    format!("[picked on your choice card {code} \"Which name ships?\": {line}]")
}

const ORCA: &str = "1 Orca (id \"orca\") \u{2014} Ship as Orca.";
const OURO: &str = "2 Ouro (id \"ouro\") \u{2014} Ship as Ouro.";

#[test]
fn a_card_in_a_text_chat_arrives_as_numbered_text_and_is_recorded_in_that_conversation() {
    let world = World::new();
    let receipt = world.send("desk", &card("imessage", "chat-1", json!({})));
    assert_eq!(receipt["delivered"], true, "{receipt}");
    assert_eq!(receipt["code"], "Q1");
    assert_eq!(receipt["shown_as"], "text");
    assert_eq!(receipt["message_id"], "imessage-1");
    assert_eq!(receipt["session"], "imessage:chat-1");
    assert_eq!(receipt["session_record"], "recorded");
    assert!(receipt.get("closed").is_none(), "{receipt}");

    let sent = world.imessage_out.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].conversation_id, "chat-1");
    assert_eq!(sent[0].text, CARD_TEXT);
    assert!(sent[0].composed_ui.is_none());
    assert_eq!(world.records("imessage:chat-1"), vec![CARD_RECORD]);
    assert!(world.records("desk").is_empty());
}

#[test]
fn a_card_answers_one_message_inline_only_when_the_agent_names_it() {
    let world = World::new();
    world.send("desk", &card("imessage", "chat-1", json!({})));
    world.send(
        "desk",
        &card("imessage", "chat-2", json!({"in_reply_to": "msg-5"})),
    );
    let targets: Vec<Option<String>> = world
        .imessage_out
        .sent()
        .into_iter()
        .map(|p| p.in_reply_to)
        .collect();
    assert_eq!(targets, [None, Some("msg-5".into())]);
}

#[test]
fn a_reply_with_an_option_number_reaches_the_turn_marked_with_the_pick_once() {
    let world = World::new();
    world.send("desk", &card("imessage", "chat-2", json!({})));

    let reply = world.reply("imessage", "chat-2", "2");
    assert_eq!(reply, seen(&format!("{}\n2", picked("Q1", OURO))));

    // The card is answered: the same number again is only a message.
    assert_eq!(world.reply("imessage", "chat-2", "2"), seen("2"));
    // An answer with the card's code, as a second press of its button sends, picks nothing.
    assert_eq!(
        world.reply("imessage", "chat-2", "Q1 1"),
        seen("[your choice card Q1 was already answered (2 Ouro), so this picked nothing]\nQ1 1")
    );
    assert_eq!(world.records("imessage:chat-2"), vec![CARD_RECORD]);
}

#[test]
fn a_card_in_teams_has_buttons_and_a_second_press_picks_nothing() {
    let world = World::new();
    let receipt = world.send("desk", &card("teams", "conv-1", json!({})));
    assert_eq!(receipt["code"], "Q1");
    assert_eq!(receipt["shown_as"], "buttons");
    assert_eq!(receipt["message_id"], "teams-1");
    assert_eq!(receipt["session"], "teams:conv-1");

    let sent = world.teams_out.sent();
    assert_eq!(sent[0].text, CARD_TEXT);
    let ui = sent[0].composed_ui.as_ref().expect("a card with buttons");
    let choice = read_choice(ui).expect("the card reads back as a choice card");
    assert_eq!(choice.code, "Q1");
    let labels: Vec<&str> = choice.options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(labels, ["Orca", "Ouro"]);

    // A button press arrives as the coded answer it sends.
    assert_eq!(
        world.reply("teams", "conv-1", "Q1 1"),
        seen(&format!("{}\nQ1 1", picked("Q1", ORCA)))
    );
    assert_eq!(
        world.reply("teams", "conv-1", "Q1 2"),
        seen("[your choice card Q1 was already answered (1 Orca), so this picked nothing]\nQ1 2")
    );
}

#[test]
fn a_label_or_a_coded_answer_with_a_note_picks_too() {
    let world = World::new();
    world.send("desk", &card("imessage", "chat-3", json!({})));
    assert_eq!(
        world.reply("imessage", "chat-3", "Ouro"),
        seen(&format!("{}\nOuro", picked("Q1", OURO)))
    );

    let second = world.send("desk", &card("imessage", "chat-3", json!({})));
    assert_eq!(second["code"], "Q2");
    assert_eq!(
        world.reply("imessage", "chat-3", "Q2 1 \u{2014} after lunch"),
        seen(&format!(
            "{}\nQ2 1 \u{2014} after lunch",
            picked("Q2", ORCA)
        ))
    );
}

#[test]
fn a_reply_that_fits_two_open_cards_answers_neither() {
    let world = World::new();
    world.send("desk", &card("imessage", "chat-4", json!({})));
    world.send("desk", &card("imessage", "chat-4", json!({})));

    assert_eq!(
        world.reply("imessage", "chat-4", "1"),
        seen("[this reply fits choice card Q1 and choice card Q2, so it answered none of them]\n1")
    );
    assert_eq!(
        world.reply("imessage", "chat-4", "Q2 1"),
        seen(&format!("{}\nQ2 1", picked("Q2", ORCA)))
    );
    // Only Q1 is open now, so a bare number answers it.
    assert_eq!(
        world.reply("imessage", "chat-4", "2"),
        seen(&format!("{}\n2", picked("Q1", OURO)))
    );
}

#[test]
fn a_card_answers_for_a_day() {
    let world = World::new();
    world.send("desk", &card("imessage", "chat-5", json!({})));
    world.send("desk", &card("imessage", "chat-6", json!({})));

    world.clock.advance(CHOICE_OPEN_MS - 1);
    assert_eq!(
        world.reply("imessage", "chat-5", "1"),
        seen(&format!("{}\n1", picked("Q1", ORCA)))
    );
    world.clock.advance(1);
    assert_eq!(world.reply("imessage", "chat-6", "1"), seen("1"));
}

#[test]
fn a_code_is_never_used_twice_in_one_conversation() {
    let world = World::new();
    assert_eq!(
        world.send("desk", &card("imessage", "chat-7", json!({})))["code"],
        "Q1"
    );
    let own = world.send("desk", &card("imessage", "chat-7", json!({"code": "Q2"})));
    assert_eq!(own["code"], "Q2");
    // The host's next code skips the one a card took for itself.
    assert_eq!(
        world.send("desk", &card("imessage", "chat-7", json!({})))["code"],
        "Q3"
    );
    assert_eq!(
        world.send("desk", &card("imessage", "chat-7", json!({"code": "L7"})))["code"],
        "L7"
    );
    assert_eq!(world.imessage_out.sent().len(), 4);

    for code in ["L7", "Q1"] {
        let why = world.refused(
            Trust::Family,
            &card("imessage", "chat-7", json!({"code": code})),
        );
        assert!(
            why.contains(&format!(
                "choice card code \"{code}\" was used in this conversation before"
            )) && why.contains("Fix:"),
            "{why}"
        );
    }
    assert_eq!(world.imessage_out.sent().len(), 4);

    // Another conversation counts its own codes.
    assert_eq!(
        world.send("desk", &card("imessage", "chat-8", json!({})))["code"],
        "Q1"
    );
}

#[test]
fn a_card_the_checks_refuse_sends_nothing_and_uses_no_code() {
    let world = World::new();
    let six: Vec<Value> = ["A", "B", "C", "D", "E", "F"]
        .iter()
        .map(|l| json!({"id": l.to_lowercase(), "label": l, "detail": format!("Pick {l}.")}))
        .collect();
    let why = world.refused(
        Trust::Family,
        &card("imessage", "chat-9", json!({"options": six})),
    );
    assert!(
        why.contains("choice card Q1 has 6 options. Fix: give it 1 to 5."),
        "{why}"
    );

    let why = world.refused(
        Trust::Family,
        &card(
            "imessage",
            "chat-9",
            json!({"options": [
                {"id": "orca", "label": "Orca", "detail": "Ship as Orca."},
                {"id": "ouro", "label": "Ouro"},
            ]}),
        ),
    );
    assert!(
        why.contains("option 2 needs `detail` (string): what picking it does, in one line"),
        "{why}"
    );

    let why = world.refused(
        Trust::Family,
        &card("imessage", "chat-9", json!({"code": "7"})),
    );
    assert!(why.contains("Fix:"), "{why}");
    assert!(world.imessage_out.sent().is_empty());
    assert!(world.records("imessage:chat-9").is_empty());

    assert_eq!(
        world.send("desk", &card("imessage", "chat-9", json!({})))["code"],
        "Q1"
    );
}

#[test]
fn sending_a_card_needs_friend_trust() {
    let world = World::new();
    let why = world.refused(Trust::Acquaintance, &card("imessage", "chat-10", json!({})));
    assert!(
        why.contains(
            "`send_choice_card` changes things and needs friend trust; effective trust is \
             Acquaintance"
        ),
        "{why}"
    );
    assert!(world.imessage_out.sent().is_empty());
}

#[test]
fn a_retried_call_neither_sends_nor_records_twice() {
    let world = World::new();
    let first = world.send("retry-session", &card("imessage", "chat-11", json!({})));
    assert_eq!(first["session_record"], "recorded");

    // The turn dies before saving its history; its call runs again with the same id and input.
    world.forget("retry-session");
    let retry = world.send("retry-session", &card("imessage", "chat-11", json!({})));
    assert_eq!(retry["replayed"], true, "{retry}");
    assert_eq!(retry["message_id"], first["message_id"]);
    assert_eq!(retry["code"], "Q1");
    assert_eq!(retry["shown_as"], "text");
    assert_eq!(retry["session_record"], "already_recorded");
    assert_eq!(world.imessage_out.sent().len(), 1);
    assert_eq!(world.records("imessage:chat-11"), vec![CARD_RECORD]);

    // The one card it sent still answers.
    assert_eq!(
        world.reply("imessage", "chat-11", "1"),
        seen(&format!("{}\n1", picked("Q1", ORCA)))
    );
}

#[test]
fn a_card_sent_into_the_conversation_the_turn_is_in_is_not_recorded_again() {
    let world = World::new();
    let receipt = world.send("imessage:chat-12", &card("imessage", "chat-12", json!({})));
    assert_eq!(receipt["session"], "imessage:chat-12");
    assert_eq!(receipt["session_record"], "skipped_current_session");
    assert!(world.records("imessage:chat-12").is_empty());
}

#[test]
fn a_sixth_card_closes_the_oldest_open_one() {
    let world = World::new();
    for n in 1..=5 {
        let receipt = world.send("desk", &card("imessage", "chat-13", json!({})));
        assert_eq!(receipt["code"], format!("Q{n}"));
        assert!(receipt.get("closed").is_none(), "{receipt}");
    }
    let sixth = world.send("desk", &card("imessage", "chat-13", json!({})));
    assert_eq!(sixth["code"], "Q6");
    assert_eq!(sixth["closed"], json!(["Q1"]));

    assert_eq!(world.reply("imessage", "chat-13", "Q1 1"), seen("Q1 1"));
    assert_eq!(
        world.reply("imessage", "chat-13", "Q6 2"),
        seen(&format!("{}\nQ6 2", picked("Q6", OURO)))
    );
}

#[test]
fn a_reply_that_fits_an_approval_and_a_card_approves_nothing() {
    let world = World::new();
    let ask = world.reply("imessage", "chat-14", "/tool wire_money {}");
    assert!(ask.contains("Approval needed"), "{ask}");
    world.send("desk", &card("imessage", "chat-14", json!({})));

    assert_eq!(
        world.reply("imessage", "chat-14", "1"),
        seen(
            "[this reply fits the approval card and choice card Q1, so it answered none of them]\n1"
        )
    );
    assert_eq!(world.wired.load(Ordering::SeqCst), 0);

    // A coded answer fits only the card.
    assert_eq!(
        world.reply("imessage", "chat-14", "Q1 2"),
        seen(&format!("{}\nQ1 2", picked("Q1", OURO)))
    );
    assert_eq!(world.wired.load(Ordering::SeqCst), 0);
}

#[test]
fn an_approval_still_answers_while_a_card_is_open() {
    let world = World::new();
    let ask = world.reply("imessage", "chat-15", "/tool wire_money {}");
    assert!(ask.contains("Approval needed"), "{ask}");
    world.send("desk", &card("imessage", "chat-15", json!({})));

    let done = world.reply("imessage", "chat-15", "approve");
    assert_eq!(world.wired.load(Ordering::SeqCst), 1, "{done}");

    // The card is still open, and now a bare number fits only it.
    assert_eq!(
        world.reply("imessage", "chat-15", "1"),
        seen(&format!("{}\n1", picked("Q1", ORCA)))
    );
}
