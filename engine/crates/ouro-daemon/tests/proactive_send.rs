//! A proactive send is written into the conversation it went to, once, so the next turn there
//! knows what the agent said. Covers `send_message` and the Control API's send endpoint, over a
//! real sense host with a plugin connected to it.

use crate::turn_watchdog::{self, step};
use ouro_core::{CancelToken, ModelError, ModelExecutor, ModelRequest, ModelStream, Role, Trust};
use ouro_core::{Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome};
use ouro_daemon::{
    ControlConfig, ControlServer, Daemon, SyntheticModel, TurnRequest, build_sense_host,
    ensure_sense_token,
};
use ouro_mind::LaneName;
use ouro_sense_host::host::Host;
use ouro_sense_host::runner::TurnRunner;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, ContentBlock, DeliveryReceipt, InboundParams, NullSink,
    OutboundParams, ReactionParams, RpcError, SenseClient, SenseHandler, code,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(20);
/// A prompt containing this makes the model wait inside its turn until the test lets it go.
const HOLD: &str = "[hold]";
/// A prompt containing this makes the model first say where things stand with `send_message`,
/// to the `reply_to` its `<turn_context>` names, then answer.
const UPDATE: &str = "[update]";
/// The phone never says whether a message that starts with this went.
const NO_ANSWER: &str = "[no answer]";
const UPDATE_TEXT: &str = "On it: checking the calendar first.";
/// With [`UPDATE`], makes the model then call `book`, which waits for an approval.
const BOOK: &str = "[book]";
/// The sender bound to an acquaintance, who writes when no one else is named.
const GUEST_PHONE: &str = "+15550100001";
/// The sender bound to a Family friend.
const FAMILY_PHONE: &str = "+15550100002";

/// Another agent, bound to a Family friend.
const PEER: &str = "did:key:z6MkBiscuit";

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
                "telegram": {"enabled": true},
                "a2a": {"enabled": true},
            },
        })
        .to_string(),
    );
    write_file(&root, "psyche/SOUL.md", "Helpful, truthful, reversible.");
    write_file(
        &root,
        "friends/friend-ari.json",
        &json!({
            "id": "friend-ari",
            "name": "Ari",
            "trustLevel": "family",
            "externalIds": [{"provider": "imessage", "externalId": FAMILY_PHONE}],
        })
        .to_string(),
    );
    write_file(
        &root,
        "friends/friend-guest.json",
        &json!({
            "id": "friend-guest",
            "name": "Guest",
            "trustLevel": "acquaintance",
            "externalIds": [{"provider": "imessage", "externalId": GUEST_PHONE}],
        })
        .to_string(),
    );
    write_file(
        &root,
        "friends/friend-biscuit.json",
        &json!({
            "id": "friend-biscuit",
            "name": "Biscuit",
            "kind": "agent",
            "trustLevel": "family",
            "externalIds": [{"provider": "a2a-agent", "externalId": PEER}],
        })
        .to_string(),
    );
    root
}

/// The plugin's side: every message the host delivered, as `(conversation_id, text)`.
#[derive(Default)]
struct Outbox {
    sent: Mutex<Vec<(String, String)>>,
    reactions: Mutex<Vec<ReactionParams>>,
    arrived: Condvar,
}

impl Outbox {
    fn sent(&self) -> Vec<(String, String)> {
        self.sent.lock().unwrap().clone()
    }

    fn wait_for(&self, count: usize) -> Vec<(String, String)> {
        let sent = self.sent.lock().unwrap();
        let (sent, waited) = self
            .arrived
            .wait_timeout_while(sent, WAIT, |sent| sent.len() < count)
            .unwrap();
        assert!(
            !waited.timed_out(),
            "waited for {count} deliveries, got {sent:?}"
        );
        sent.clone()
    }
}

impl SenseHandler for Outbox {
    fn reaction(&self, params: ReactionParams) -> Result<DeliveryReceipt, RpcError> {
        self.reactions.lock().unwrap().push(params);
        Ok(DeliveryReceipt {
            external_message_id: "tap-1".into(),
            delivered_at: 1_000,
            other_message_ids: vec![],
        })
    }

    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let mut sent = self.sent.lock().unwrap();
        sent.push((params.conversation_id, params.text));
        let external_message_id = format!("imsg-{}", sent.len());
        if sent
            .last()
            .is_some_and(|(_, text)| text.starts_with(NO_ANSWER))
        {
            self.arrived.notify_all();
            return Err(RpcError::new(code::UNCONFIRMED, "no answer"));
        }
        self.arrived.notify_all();
        Ok(DeliveryReceipt {
            external_message_id,
            delivered_at: 1_000,
            other_message_ids: vec![],
        })
    }
}

#[derive(Default)]
struct Hold {
    waiting: bool,
    released: bool,
}

/// The synthetic model, keeping every request it is sent.
#[derive(Default)]
struct SeeingModel {
    requests: Mutex<Vec<ModelRequest>>,
    hold: Mutex<Hold>,
    hold_changed: Condvar,
}

impl SeeingModel {
    /// The messages, in order, that the model was shown when it answered `prompt`.
    fn shown_with(&self, prompt: &str) -> Vec<(Role, String)> {
        let requests = self.requests.lock().unwrap();
        let request = requests
            .iter()
            .find(|r| {
                r.messages
                    .last()
                    .is_some_and(|m| m.role == Role::User && m.text().contains(prompt))
            })
            .unwrap_or_else(|| panic!("the model was never asked about {prompt:?}"));
        request
            .messages
            .iter()
            .map(|m| (m.role, m.text()))
            .collect()
    }

    fn wait_until_held(&self) {
        let hold = self.hold.lock().unwrap();
        let (_hold, waited) = self
            .hold_changed
            .wait_timeout_while(hold, WAIT, |h| !h.waiting)
            .unwrap();
        assert!(!waited.timed_out(), "no turn reached the model with {HOLD}");
    }

    fn release(&self) {
        self.hold.lock().unwrap().released = true;
        self.hold_changed.notify_all();
    }
}

impl ModelExecutor for SeeingModel {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        self.requests.lock().unwrap().push(request.clone());
        let held = request
            .messages
            .last()
            .is_some_and(|m| m.role == Role::User && said(&m.text()).contains(HOLD));
        if held {
            let mut hold = self.hold.lock().unwrap();
            hold.waiting = true;
            self.hold_changed.notify_all();
            let _released = self
                .hold_changed
                .wait_timeout_while(hold, WAIT, |h| !h.released)
                .unwrap();
        }
        if let Some(reply_to) = update_call(request) {
            let call = ouro_core::ContentBlock::tool_use(
                "update-1",
                "send_message",
                json!({"sense": reply_to["sense"], "conversation_id": reply_to["conversation_id"], "text": UPDATE_TEXT}),
            );
            let events = [
                ouro_core::ModelEvent::Block(call),
                ouro_core::ModelEvent::Stop(ouro_core::StopReason::ToolUse),
            ];
            return Ok(Box::new(events.into_iter().map(Ok)));
        }
        if books_next(request) {
            let call = ouro_core::ContentBlock::tool_use("book-1", "book", json!({}));
            let events = [
                ouro_core::ModelEvent::Block(call),
                ouro_core::ModelEvent::Stop(ouro_core::StopReason::ToolUse),
            ];
            return Ok(Box::new(events.into_iter().map(Ok)));
        }
        SyntheticModel.complete(request, cancel)
    }
}

/// Called with the name of each call [`Book`] runs.
type OnCall = Arc<Mutex<Option<Box<dyn Fn(&str) + Send>>>>;

/// Books a table, once a person approved it.
struct Book(OnCall);

impl ToolExecutor for Book {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("book", "Book a table.", json!({"type": "object"}))
                .with_effect(Effect::Consequential, true)
                .in_chat(),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        if let Some(on_call) = &*self.0.lock().unwrap() {
            on_call(&call.name);
        }
        assert!(ctx.approved);
        ToolOutcome::ok("booked")
    }
}

/// Whether `request` answers the update a [`BOOK`] turn just sent.
fn books_next(request: &ModelRequest) -> bool {
    let asked = |m: &ouro_core::Message| m.text().contains(BOOK);
    request.messages.iter().any(asked)
        && request.messages.last().is_some_and(|m| {
            m.content.iter().any(|b| {
                matches!(b, ouro_core::ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "update-1")
            })
        })
}

/// The `reply_to` of a turn that asked for an [`UPDATE`] and has not sent it yet.
fn update_call(request: &ModelRequest) -> Option<Value> {
    let last = request.messages.last()?;
    if last.role != Role::User || !last.text().contains(UPDATE) {
        return None;
    }
    let context = ouro_mind::prompt::turn_context_of(last)?;
    let line = context.lines().find_map(|l| l.strip_prefix("reply_to: "))?;
    serde_json::from_str(line).ok()
}

/// Connects a plugin for `sense` to `host` over an in-memory connection.
fn connect(host: &Host, sense: &str, token: &str, outbox: Arc<impl SenseHandler>) -> SenseClient {
    let host = host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        let host = host.clone();
        std::thread::spawn(move || host.serve_connection(host_end));
        Ok(plugin_end)
    };
    let plugin = SenseClient::start(
        ClientConfig::new(
            sense,
            token,
            Capabilities {
                reactions: true,
                ..Default::default()
            },
        ),
        Arc::new(connector),
        outbox,
        Arc::new(NullSink),
    );
    assert!(plugin.wait_connected(WAIT));
    plugin
}

fn keep_off_board(root: &Path, entries: Value) {
    let mut agent: Value =
        serde_json::from_slice(&std::fs::read(root.join("agent.json")).unwrap()).unwrap();
    agent["senses"]["a2a"]["keepOffBoard"] = entries;
    write_file(root, "agent.json", &agent.to_string());
}

#[test]
fn a2a_board_changes_before_the_next_send_even_when_a_read_fails() {
    use sha2::Digest;

    struct Peer {
        file: PathBuf,
        boards: Mutex<Vec<Option<Value>>>,
        messages: Outbox,
    }
    impl SenseHandler for Peer {
        fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            let board = sense_a2a::board_for(&self.file, &params.conversation_id);
            self.boards.lock().unwrap().push(board);
            self.messages.outbound(params)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_machine("sender"));
    let host = build_sense_host(
        daemon.clone(),
        Arc::new(SyntheticModel),
        LaneName::Outward,
        vec![],
    )
    .unwrap();
    let (_, token) = ensure_sense_token(&root, "a2a").unwrap();
    let peer = Arc::new(Peer {
        file: root.join("state/senses/a2a/board.json"),
        boards: Mutex::default(),
        messages: Outbox::default(),
    });
    let plugin = connect(&host, "a2a", &token, peer.clone());
    let send = |key: &str| {
        host.send_proactive_with_attachments("a2a", PEER, None, key, &[], key)
            .unwrap()
    };
    let task = |title: &str| {
        write_file(
            &root,
            "desk/side-job/boat/task.md",
            &format!("---\ntitle: {title}\nstatus: processing\n---\n\nSoon.\n"),
        )
    };
    let log = "desk/side-job/boat/log.md";
    task("Paint");
    write_file(&root, log, "Blue\nHarbor");
    keep_off_board(&root, json!(["job/", "Quill"]));
    let receipt = send("one");
    assert_eq!(send("one"), receipt);
    task("Mend!");
    send("two");
    keep_off_board(
        &root,
        json!(["blue-harbor", "Harbor", "Blue Harbor", "job/", "", "job/"]),
    );
    send("three");
    assert_eq!(
        daemon.peer_board()["kept_off"]["unused"],
        json!(["job/", "", "job/"])
    );
    write_file(&root, log, "Grey\nHarbor");
    keep_off_board(&root, json!(["Blue Harbor"]));
    send("four");
    // An unreadable log could hide a match. A card without a log is still eligible.
    std::fs::write(root.join(log), [0xff]).unwrap();
    send("five");
    std::fs::remove_file(root.join(log)).unwrap();
    send("six");
    std::fs::remove_file(root.join("agent.json")).unwrap();
    send("seven");
    std::fs::remove_file(root.join("friends/friend-biscuit.json")).unwrap();
    send("eight");
    plugin.shutdown();
    assert_eq!(
        peer.messages.sent(),
        [
            "one", "two", "three", "four", "five", "six", "seven", "eight"
        ]
        .map(|key| (PEER.to_owned(), key.to_owned()))
    );
    let mark = format!("{:x}", sha2::Sha256::digest(FAMILY_PHONE));
    let board = |title: Option<&str>| {
        let cards: Vec<_> = title
            .into_iter()
            .map(|title| {
                json!({
                    "id":"side-job/boat", "title":title, "status":"processing",
                    "next":"", "waiting":[], "said":[]
                })
            })
            .collect();
        Some(json!({"cards":cards, "serves":[mark], "lessons":[], "limits":[]}))
    };
    assert_eq!(
        *peer.boards.lock().unwrap(),
        [
            board(Some("Paint")),
            board(Some("Mend!")),
            board(None),
            board(Some("Mend!")),
            board(None),
            board(Some("Mend!")),
            board(None),
            None
        ]
    );
}

#[test]
fn a2a_board_on_a_large_desk() {
    large_desk(1);
}

/// Time the whole hook between journaling a send and starting its transport timeout.
#[test]
#[cfg(not(debug_assertions))]
fn a2a_board_wait_on_a_large_desk() {
    let waits = large_desk(3);
    // #3593 (2026-12-24) budgets about 100 ms per send on a desk this size in a release build.
    assert!(
        waits
            .iter()
            .all(|(_, wait)| *wait <= Duration::from_millis(100)),
        "{waits:?}"
    );
}

fn large_desk(rounds: usize) -> Vec<(&'static str, Duration)> {
    use ouro_sense_host::runner::TurnRunner;
    use sha2::Digest;
    use std::time::{Instant, SystemTime};

    // On the Linux runner, report time on CPU and runnable but waiting for CPU separately.
    // Neither is subtracted from the wall clock. Other waits, including I/O, still count.
    fn scheduling() -> Option<(Duration, Duration)> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let stat = std::fs::read_to_string("/proc/thread-self/schedstat").ok()?;
        let mut fields = stat.split_whitespace();
        let mut next = || Some(Duration::from_nanos(fields.next()?.parse().ok()?));
        Some((next()?, next()?))
    }

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_machine("sender"));
    let store = daemon.arc_store().unwrap();
    let runner = ouro_daemon::DaemonTurnRunner::new(
        daemon.clone(),
        Arc::new(SyntheticModel),
        LaneName::Outward,
    );
    let file = root.join("state/senses/a2a/board.json");
    let mark = format!("{:x}", sha2::Sha256::digest(FAMILY_PHONE));
    let payload = json!({"sense_id": "a2a", "params": {
        "conversation_id": PEER, "sender_external_id": PEER, "transport_meta": {
            "peer": true, "board": {"serves": [mark], "cards": [{"id":"home/garden", "next":"x".repeat(32 * 1024)}]}
        }
    }});
    for i in 0..256 {
        store
            .record_inbound(
                &ouro_arc::InboundEvent {
                    transport: "a2a",
                    idempotency_key: &format!("a2a:{i}"),
                    payload: &payload,
                },
                i,
            )
            .unwrap();
    }
    let log =
        "Checked the paint, ordered the brushes and arranged to meet on the dock.\n".repeat(850);
    let mut rows = Vec::new();
    let mut ids = Vec::new();
    let now = SystemTime::now();
    for i in (0..64).rev() {
        let id = format!("track{}/boat{i}", i % 4);
        let card = format!("desk/{id}");
        write_file(
            &root,
            &format!("{card}/task.md"),
            &format!("---\ntitle: Boat {i}\nstatus: processing\n---\n\n**Next step:** Paint it.\n"),
        );
        write_file(
            &root,
            &format!("{card}/log.md"),
            &format!("{log}Port-{}", i % 4),
        );
        for file in ["task.md", "log.md"] {
            std::fs::File::options()
                .write(true)
                .open(root.join(&card).join(file))
                .unwrap()
                .set_modified(now - Duration::from_secs(64 - i))
                .unwrap();
        }
        rows.push(
            json!({"id":id, "title":format!("Boat {i}"), "status":"processing",
            "next":"Paint it.", "waiting":[], "said":[]}),
        );
        ids.push(id);
    }
    write_file(
        &root,
        "psyche/TACIT.md",
        "- Check the tide before calling Port 1.\n",
    );
    write_file(
        &root,
        "friends/_impressions/limits.json",
        &json!([{
            "about": {"person":"friend-ari"}, "saidBy":"friend-ari", "kind":"limit",
            "basis":"stated", "text":"Do not call Port 2 after sunset."
        }])
        .to_string(),
    );
    // #3593 (2026-12-24): 95 exclusions on the sender; about 100 ms left for the board.
    let misses: Vec<_> = (0..95)
        .map(|i| match i % 3 {
            0 => format!("other{i}/"),
            1 => format!("Far Harbor {i}"),
            _ => format!("藍港{i}"),
        })
        .collect();
    let hits = ["Port 0", "Port 1", "Port 2", "Port 3"].map(String::from);
    let mut early = misses.clone();
    let mut late = misses.clone();
    let tail = misses.len() - hits.len();
    early[..hits.len()].clone_from_slice(&hits);
    late[tail..].clone_from_slice(&hits);
    let all = json!({"serves":[mark], "cards":rows,
        "lessons":["- Check the tide before calling Port 1."],
        "limits":[{"about":"Ari", "text":"Do not call Port 2 after sunset."}]});
    let none = json!({"serves":[mark], "cards":[], "lessons":[], "limits":[]});
    let cases = [
        ("empty", json!([]), json!([]), &all),
        (
            "early hits",
            json!(early),
            json!(&misses[hits.len()..]),
            &none,
        ),
        ("nonmatching", json!(misses), json!(misses), &all),
        ("late hits", json!(late), json!(&misses[..tail]), &none),
    ];
    let mut waits = Vec::new();
    for round in 1..=rounds {
        for (case, list, _, expected) in &cases {
            keep_off_board(&root, list.clone());
            let before = scheduling();
            let start = Instant::now();
            runner.sending("a2a");
            let elapsed = start.elapsed();
            let usage =
                before
                    .zip(scheduling())
                    .and_then(|((cpu, queue), (end_cpu, end_queue))| {
                        Some((end_cpu.checked_sub(cpu)?, end_queue.checked_sub(queue)?))
                    });
            eprintln!("A2A board {round} {case}: wall={elapsed:?}, (cpu, runnable_wait)={usage:?}");
            waits.push((*case, elapsed));
            let saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            assert_eq!(saved, json!({"boards":{(PEER):expected}}), "{case}");
        }
    }
    // The sender's private report isn't written to the peer's file. Check it outside the timer.
    for (case, list, unused, expected) in cases {
        keep_off_board(&root, list.clone());
        let hidden = expected == &none;
        let cards = if hidden { ids.as_slice() } else { &[] };
        let count = usize::from(hidden);
        assert_eq!(
            daemon.peer_board(),
            json!({
                "boards":{(PEER):expected}, "names":{(PEER):"Biscuit"},
                "kept_off":{"by":list, "unused":unused, "cards":cards, "lessons":count, "limits":count}
            }),
            "{case}"
        );
    }
    waits
}

/// What went wrong: a text from a number nobody knows got a full model turn. Now it costs no
/// model call and gets no answer, and the agent finds out at its next Family turn.
#[test]
fn a_text_from_an_unknown_number_never_reaches_the_model_and_family_turns_hear_of_it() {
    let world = World::new();
    let host = world.daemon.sense_host().unwrap();
    let asked = || world.model.requests.lock().unwrap().len();
    world.deliver_from("+15550100999", "chat-new", "hi, is this the assistant?");
    // The same stranger in a group with people the agent knows.
    world.deliver_from("+15550100999", "club", "hey everyone");
    assert!(host.wait_idle(WAIT));
    assert_eq!(asked(), 0);
    assert!(world.outbox.sent().is_empty(), "{:?}", world.outbox.sent());

    // Someone outside the family is still answered in that group, and isn't told who else wrote.
    world.deliver_from(GUEST_PHONE, "club", "what time is it on?");
    world.outbox.wait_for(1);
    assert!(host.wait_idle(WAIT));
    let shown = |prompt: &str| world.model.shown_with(prompt).pop().unwrap().1;
    let guest = shown("what time is it on?");
    assert!(!guest.contains("a stranger, "), "{guest}");
    // Nor does any of what the stranger said there come with their turn.
    let given = world.model.shown_with("what time is it on?");
    assert!(
        !given.iter().any(|(_, text)| text.contains("hey everyone")),
        "{given:?}"
    );

    world.deliver_from(FAMILY_PHONE, "chat-ari", "anything new?");
    world.outbox.wait_for(2);
    let family = shown("anything new?");
    // The one in the group is behind that chat's newer send, which the first look only counts.
    for told in [
        "imessage:chat-new <1m ago: a stranger, +15550100999, wrote",
        "- 1 earlier in imessage chat with Guest: peek_session",
    ] {
        assert!(family.contains(told), "{told}: {family}");
    }
    assert!(!family.contains("is this the assistant"), "{family}");
}

#[test]
fn rest_reacts_in_its_own_chat_to_the_message_it_names_and_never_sends_text() {
    let world = World::new();
    for (id, sender, to) in [
        ("first", FAMILY_PHONE, ""),
        ("named", FAMILY_PHONE, r#","react_to":"later""#),
        ("blank", FAMILY_PHONE, r#","react_to":"""#),
        ("second", GUEST_PHONE, ""),
    ] {
        let p = InboundParams {
            idempotency_key: id.into(),
            transport: "imessage".into(),
            conversation_id: "club".into(),
            thread_id: None,
            sender_external_id: sender.into(),
            sent_at: 1_000,
            content_blocks: vec![ContentBlock::Text {
                text: format!(r#"/tool rest {{"reason":"already answered","react":"heart"{to}}}"#),
            }],
            attachments: vec![],
            transport_meta: json!({"message_id":id}),
        };
        let plugin = world.plugin.as_ref().unwrap();
        assert!(plugin.send_inbound(&p).unwrap().accepted);
        assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
        assert!(plugin.send_inbound(&p).unwrap().duplicate);
    }
    assert!(world.outbox.sent().is_empty(), "{:?}", world.outbox.sent());
    let reactions = world.outbox.reactions.lock().unwrap();
    let landed: Vec<_> = (reactions.iter())
        .map(|r| (&*r.conversation_id, &*r.target_external_id, &*r.name))
        .collect();
    assert_eq!(
        landed,
        [
            ("club", "first", "heart"),
            ("club", "later", "heart"),
            ("club", "blank", "heart")
        ]
    );
}

/// A daemon serving the Control API, with an `imessage` plugin connected to its sense host.
struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    daemon: Arc<Daemon>,
    model: Arc<SeeingModel>,
    plugin: Option<SenseClient>,
    outbox: Arc<Outbox>,
    keys: AtomicUsize,
    on_call: OnCall,
}

impl World {
    fn new() -> Self {
        Self::in_dir(
            tempfile::tempdir().unwrap(),
            Arc::new(ouro_core::SystemClock),
        )
    }

    fn at_send_time() -> (Self, Arc<ouro_core::ManualClock>) {
        let clock = Arc::new(ouro_core::ManualClock::new(1_700_000_000_000));
        (
            Self::in_dir(tempfile::tempdir().unwrap(), clock.clone()),
            clock,
        )
    }

    fn in_dir(dir: tempfile::TempDir, clock: Arc<dyn ouro_core::Clock>) -> Self {
        let root = bundle(dir.path());
        let on_call = OnCall::default();
        let daemon = Arc::new(
            Daemon::open(&root)
                .unwrap()
                .with_clock(clock)
                .with_extra_tools(Arc::new(Book(Arc::clone(&on_call)))),
        );
        let model = Arc::new(SeeingModel::default());
        let executor: Arc<dyn ModelExecutor> = model.clone();
        let host = build_sense_host(
            Arc::clone(&daemon),
            Arc::clone(&executor),
            LaneName::Outward,
            vec![],
        )
        .unwrap();
        // A control server would attach it too, and start a scheduler that takes the due tasks a
        // test means to run with its own.
        daemon.attach_sense_host(host.clone());
        let (_, token) = ensure_sense_token(&root, "imessage").unwrap();
        let outbox = Arc::new(Outbox::default());
        let plugin = connect(&host, "imessage", &token, Arc::clone(&outbox));
        Self {
            _dir: dir,
            root,
            daemon,
            model,
            plugin: Some(plugin),
            outbox,
            keys: AtomicUsize::new(0),
            on_call,
        }
    }

    fn next_key(&self, what: &str) -> String {
        format!("{what}-{}", self.keys.fetch_add(1, Ordering::SeqCst))
    }

    /// Runs a turn in `session` whose model calls `send_message` to `conversation_id`, and
    /// returns the tool's receipt.
    fn send_message(&self, session: &str, conversation_id: &str, text: &str) -> Value {
        let receipt = self.send_message_text(session, conversation_id, text);
        serde_json::from_str(&receipt).unwrap_or_else(|e| panic!("receipt {receipt:?}: {e}"))
    }

    /// The tool result as the model saw it (a long one is cut short).
    fn send_message_text(&self, session: &str, conversation_id: &str, text: &str) -> String {
        let call = json!({"sense": "imessage", "conversation_id": conversation_id, "text": text});
        let mut req = TurnRequest::new(session, &format!("/tool send_message {call}"));
        req.trust = Trust::Family;
        req.inbound_key = Some(self.next_key("turn"));
        let executor: Arc<dyn ModelExecutor> = self.model.clone();
        let report = self.daemon.run_turn_arc(&req, executor).unwrap();
        assert_eq!(report.status, "completed", "{}", report.text);
        report
            .text
            .strip_prefix("synthetic: tool result: ")
            .unwrap_or_else(|| panic!("no tool result in {:?}", report.text))
            .to_string()
    }

    /// A person writes `text` in `conversation_id`; returns once the host accepted it.
    fn deliver(&self, conversation_id: &str, text: &str) {
        assert!(self.deliver_from(GUEST_PHONE, conversation_id, text));
    }

    /// Whether the host accepts what `sender` writes, now journaled.
    fn deliver_from(&self, sender: &str, conversation_id: &str, text: &str) -> bool {
        let plugin = self.plugin.as_ref().unwrap();
        let ack = plugin
            .send_inbound(&InboundParams {
                idempotency_key: self.next_key("inbound"),
                transport: "imessage".into(),
                conversation_id: conversation_id.into(),
                thread_id: None,
                sender_external_id: sender.into(),
                sent_at: 1_000,
                content_blocks: vec![ContentBlock::Text { text: text.into() }],
                attachments: Vec::new(),
                transport_meta: Value::Null,
            })
            .unwrap();
        assert!(!ack.duplicate, "{ack:?}");
        ack.accepted
    }

    /// A person writes `text` in `conversation_id`; returns the agent's reply there.
    fn inbound(&self, conversation_id: &str, text: &str) -> String {
        let before = self.outbox.sent().len();
        self.deliver(conversation_id, text);
        let (to, reply) = self.outbox.wait_for(before + 1)[before].clone();
        assert_eq!(to, conversation_id);
        reply
    }

    /// `session`'s history as `(role, text)`.
    fn history(&self, session: &str) -> Vec<(String, String)> {
        let conversation = self.daemon.read_conversation(session).unwrap();
        conversation["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                (
                    m["role"].as_str().unwrap().to_string(),
                    m["text"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    /// The agent's messages in `session` that record a proactive send.
    fn records(&self, session: &str) -> Vec<String> {
        self.history(session)
            .into_iter()
            .filter(|(role, text)| role == "assistant" && text.starts_with("[you sent this "))
            .map(|(_, text)| text)
            .collect()
    }

    /// Loses `session`'s history, as when a turn dies before saving it.
    fn forget(&self, session: &str) {
        let path = self
            .root
            .join("state")
            .join("sessions")
            .join(format!("{session}.history.json"));
        std::fs::remove_file(&path).unwrap();
        ouro_arc::ArcStore::open_bundle(&self.root)
            .unwrap()
            .delete_session_history_blob(session)
            .unwrap();
        // The same message is worked on again.
        rusqlite::Connection::open(ouro_arc::bundle_db_path(&self.root))
            .unwrap()
            .execute(
                "UPDATE turn_attempts SET status = 'pending', attempts = 0",
                [],
            )
            .unwrap();
        self.keys.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(plugin) = self.plugin.take() {
            step("shutting down the plugin");
            plugin.shutdown();
        }
    }
}

/// Asserts the model saw `record` as the agent's own message before the person's `prompt`.
fn assert_seen_before(shown: &[(Role, String)], record: &str, prompt: &str) {
    let recorded_at = shown
        .iter()
        .position(|(role, text)| *role == Role::Assistant && text == record)
        .unwrap_or_else(|| panic!("the model was not shown {record:?}: {shown:?}"));
    let asked_at = shown
        .iter()
        .rposition(|(role, text)| *role == Role::User && text.contains(prompt))
        .unwrap();
    assert!(recorded_at < asked_at, "{shown:?}");
}

fn sent_by(session: &str, text: &str) -> String {
    format!(
        "[you sent this to this chat via send_message from {session} at 2023-11-14T22:13:20Z] {text}"
    )
}

#[test]
fn a_fresh_turn_sees_who_sent_the_second_line_and_when() {
    let mut seen = Vec::new();
    let line = "The bridge is open.";
    let question = "Did the second line go out?";
    for _ in 0..3 {
        let (world, clock) = World::at_send_time();
        world.inbound(
            "bridge",
            "Give me the first line. Another session will send the second.",
        );
        let host = world.daemon.sense_host().unwrap();
        assert!(host.wait_idle(WAIT));
        let receipt = world.send_message("cli:dispatch", "bridge", line);
        assert_eq!(receipt["delivered"], true, "{receipt}");
        clock.advance(60_000);
        world.inbound("bridge", question);
        assert!(host.wait_idle(WAIT));

        let sent = world.outbox.sent();
        assert_eq!(sent.len(), 3, "{sent:?}");
        assert_eq!(sent[1], ("bridge".into(), line.into()));
        assert!(sent.iter().all(|(_, text)| !text.contains("cli:dispatch")));
        let requests = world.model.requests.lock().unwrap();
        let next = requests.last().unwrap();
        assert!(next.messages.last().unwrap().text().contains(question));
        let messages = ouro_core::message::sendable_messages(&next.messages);
        let records: Vec<_> = messages.iter().filter(|m| m.proactive_outbound).collect();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].role, Role::Assistant);
        seen.push(records[0].text());
    }
    // A guest's turn isn't told which session it was.
    assert_eq!(seen, vec![sent_by("elsewhere", line); 3]);
}

#[test]
fn a_live_send_taken_by_the_turn_stays_in_its_history_once() {
    let (world, clock) = World::at_send_time();
    let host = world.daemon.sense_host().unwrap();
    let ask = format!(r#"/tool sense_status {{"note":"{HOLD}"}}"#);
    world.deliver_from(FAMILY_PHONE, "bridge", &ask);
    world.model.wait_until_held();

    let recorder = world.daemon.outbound_recorder("send_message");
    let line = "The bridge is open.";
    let send = || {
        recorder
            .send(&host, "imessage", "bridge", line, "bridge-1", Some("cli:w"))
            .unwrap()
    };
    assert!(send().steered);
    clock.advance(60_000);
    assert!(send().replayed);
    world.model.release();
    assert!(host.wait_idle(WAIT));
    let words = sent_by("cli:w", line);
    let shown = |request: &ModelRequest, words: &str| {
        request
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter(|b| matches!(b, ouro_core::ContentBlock::Text { text, .. } if text == words))
            .count()
    };
    assert_eq!(
        shown(world.model.requests.lock().unwrap().last().unwrap(), &words),
        1
    );
    assert!(world.records("imessage:bridge").is_empty());
    world.inbound("bridge", "Did it go out?");
    assert_eq!(
        shown(
            world.model.requests.lock().unwrap().last().unwrap(),
            &sent_by("elsewhere", line)
        ),
        1
    );
    let sent = world.outbox.sent();
    assert_eq!(sent.iter().filter(|(_, text)| text == line).count(), 1);
    assert!(sent.iter().all(|(_, text)| !text.contains("cli:w")));
}

#[test]
fn a_reply_to_a_send_message_arrives_in_a_conversation_that_holds_the_sent_message() {
    let (world, _) = World::at_send_time();
    let text = "Your package arrived at the front desk.";
    let receipt = world.send_message("cli:owner", "chat-1", text);
    assert_eq!(receipt["delivered"], true);
    assert_eq!(receipt["message_id"], "imsg-1");
    assert_eq!(receipt["session"], "imessage:chat-1");
    assert!(receipt.get("session_record").is_none(), "{receipt}");
    assert_eq!(world.outbox.sent(), vec![("chat-1".into(), text.into())]);

    let record = sent_by("cli:owner", text);
    let reply = world.inbound("chat-1", "Thanks! Which desk?");
    assert!(reply.contains("Which desk?"), "{reply}");
    assert_seen_before(
        &world.model.shown_with("Thanks! Which desk?"),
        &sent_by("elsewhere", text),
        "Thanks! Which desk?",
    );
    assert_eq!(world.records("imessage:chat-1"), vec![record]);
    assert!(world.records("cli:owner").is_empty());
}

/// An agent that knows the chat only by its session id (from peek_session or a friend's handle)
/// reaches the same conversation as one that passes the bare id.
#[test]
fn a_send_message_to_a_session_id_reaches_that_sessions_conversation() {
    let world = World::new();
    let text = "Same chat, named by its session.";
    let receipt = world.send_message("cli:owner", "imessage:chat-1", text);
    assert_eq!(receipt["delivered"], true, "{receipt}");
    assert_eq!(receipt["session"], "imessage:chat-1");
    assert_eq!(world.outbox.sent(), vec![("chat-1".into(), text.into())]);
}

#[cfg(unix)]
#[test]
fn a_delivered_send_message_whose_history_cannot_be_saved_says_so() {
    use std::os::unix::fs::PermissionsExt;
    let world = World::new();
    // A read-only outbound-records folder: the send goes, saving it into the chat cannot.
    let records = world.root.join("state/outbound-records");
    std::fs::create_dir_all(&records).unwrap();
    std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o500)).unwrap();
    let receipt = world.send_message_text("cli:owner", "chat-9", "The keys are under the mat.");
    std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o700)).unwrap();
    for part in [
        r#""delivered":true"#,
        r#""session_record":"failed""#,
        r#""session_record_error":"cannot write "#,
    ] {
        assert!(receipt.contains(part), "{receipt}");
    }
    assert_eq!(world.outbox.sent().len(), 1);
}

#[test]
fn a_control_api_send_is_recorded_once_even_when_the_request_is_retried() {
    let (world, _) = World::at_send_time();
    let server = ControlServer::start(
        Arc::clone(&world.daemon),
        world.model.clone(),
        world.daemon.sense_host(),
        ControlConfig {
            bind_addr: "127.0.0.1:0".into(),
            write_descriptor: false,
            ..ControlConfig::default()
        },
    )
    .unwrap();
    let client = server.client();
    let body = json!({
        "conversation_id": "chat-2",
        "text": "Running ten minutes late.",
        "idempotency_key": "api-late-1",
    });
    let first = client.send_sense_message("imessage", &body).unwrap();
    assert_eq!(first["ok"], true);
    assert_eq!(first["session"], "imessage:chat-2");
    assert!(first.get("session_record").is_none(), "{first}");
    assert!(first.get("replayed").is_none(), "{first}");

    let retry = client.send_sense_message("imessage", &body).unwrap();
    assert_eq!(retry["message_id"], first["message_id"]);
    assert_eq!(retry["replayed"], true);
    assert!(retry.get("session_record").is_none(), "{retry}");
    assert_eq!(world.outbox.sent().len(), 1);

    let record = "[you sent this to this chat via the Control API at 2023-11-14T22:13:20Z] Running ten minutes late.";
    world.inbound("chat-2", "No problem, see you soon.");
    assert_seen_before(
        &world.model.shown_with("No problem, see you soon."),
        record,
        "No problem, see you soon.",
    );
    assert_eq!(world.records("imessage:chat-2"), vec![record]);
}

#[test]
fn a_send_into_a_conversation_whose_turn_is_running_lands_when_that_turn_ends() {
    let (world, _) = World::at_send_time();
    world.deliver("chat-3", &format!("{HOLD} Are we still on for tonight?"));
    world.model.wait_until_held();

    let receipt = world.send_message("cli:owner", "chat-3", "Your table is booked for 7.");
    assert!(receipt.get("session_record").is_none(), "{receipt}");
    assert!(world.records("imessage:chat-3").is_empty());

    world.model.release();
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    let sent = world.outbox.sent();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(
        sent[1],
        ("chat-3".into(), "Your table is booked for 7.".into())
    );
    let history = world.history("imessage:chat-3");
    assert_eq!(
        history.last().unwrap(),
        &(
            "assistant".to_string(),
            sent_by("cli:owner", "Your table is booked for 7.")
        ),
        "{history:?}"
    );

    world.inbound("chat-3", "Perfect, thank you.");
    assert_eq!(
        world.records("imessage:chat-3"),
        vec![sent_by("cli:owner", "Your table is booked for 7.")]
    );
}

#[test]
fn a_send_that_waited_behind_a_held_conversation_lands_before_the_next_turn_there() {
    let (world, clock) = World::at_send_time();
    let lock = world.daemon.session_lock("imessage:chat-4");
    let busy = lock.lock().unwrap();
    let receipt = world.send_message("cli:owner", "chat-4", "The plumber comes at noon.");
    assert!(receipt.get("session_record").is_none(), "{receipt}");
    clock.advance(60_000);
    drop(busy);

    let record = sent_by("cli:owner", "The plumber comes at noon.");
    world.inbound("chat-4", "Noon works.");
    assert_seen_before(
        &world.model.shown_with("Noon works."),
        &sent_by("elsewhere", "The plumber comes at noon."),
        "Noon works.",
    );
    assert_eq!(world.records("imessage:chat-4"), vec![record]);
}

#[test]
fn a_send_into_the_conversation_the_turn_is_in_is_not_recorded_again() {
    let world = World::new();
    let receipt = world.send_message("imessage:chat-5", "chat-5", "Sending the photo now.");
    assert_eq!(receipt["session"], "imessage:chat-5");
    assert!(receipt.get("session_record").is_none(), "{receipt}");
    assert!(world.records("imessage:chat-5").is_empty());
    assert!(
        world
            .history("imessage:chat-5")
            .iter()
            .any(|(role, text)| role == "user" && text.contains("Sending the photo now."))
    );
}

#[test]
fn a_mid_turn_update_to_the_turns_own_reply_to_is_sent_once_and_kept_once_in_history() {
    let world = World::new();
    world.deliver_from(
        FAMILY_PHONE,
        "chat-9",
        &format!("{UPDATE} Am I free Friday?"),
    );
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    // The turn also ended in text: handed back to it, never sent as a second bubble.
    assert_eq!(
        world.outbox.sent(),
        [("chat-9".to_string(), UPDATE_TEXT.to_string())]
    );
    let store = world.daemon.arc_store().unwrap();
    assert!(
        store
            .echoes_imessage("imessage:imessage:inbound-0", "chat-9", UPDATE_TEXT)
            .unwrap()
    );
    assert!(
        !store
            .echoes_imessage("imessage:imessage:inbound-1", "chat-9", UPDATE_TEXT)
            .unwrap()
    );
    let history = world.history("imessage:chat-9");
    let note = history
        .iter()
        .filter(|(_, text)| text == ouro_core::waiting::NOT_SENT);
    assert_eq!(note.count(), 1, "{history:?}");

    // The call itself is the turn's record of the update, so the next turn there sees it once,
    // with no `[you sent this ...]` copy.
    assert!(world.records("imessage:chat-9").is_empty());
    world.deliver_from(FAMILY_PHONE, "chat-9", "Thanks!");
    world.outbox.wait_for(2);
    let requests = world.model.requests.lock().unwrap();
    let next = requests
        .iter()
        .rfind(|r| {
            r.messages
                .last()
                .is_some_and(|m| m.text().contains("Thanks!"))
        })
        .unwrap();
    let shown = serde_json::to_string(&next.messages).unwrap();
    assert_eq!(shown.matches(UPDATE_TEXT).count(), 1, "{shown}");
}

#[test]
fn resuming_an_imessage_turn_does_not_borrow_an_intervening_successful_send() {
    use ouro_core::{ContentBlock as Block, ModelEvent, StopReason};
    use ouro_mind::testing::ScriptedModel;

    let world = World::new();
    let mut req = TurnRequest::new("imessage:table", "What time?");
    req.transport = Some("imessage".into());
    req.inbound_key = Some("turn-a".into());
    req.trust = Trust::Family;
    let stop = ScriptedModel::new(Box::new(|_, step| {
        if step != 0 {
            return Err(ModelError::Unavailable("interrupted".into()));
        }
        Ok(vec![
            ModelEvent::Block(Block::tool_use("look", "sense_status", json!({}))),
            ModelEvent::Stop(StopReason::ToolUse),
        ])
    }));
    let run = |model: &dyn ModelExecutor| {
        world
            .daemon
            .run_turn_unjournaled(&req, model, CancelToken::new())
    };
    assert!(run(&stop).is_err());
    assert_eq!(
        world.send_message("imessage:table", "table", "Yes.")["delivered"],
        true
    );
    let report = run(&SyntheticModel).unwrap();
    assert_eq!(report.status, "completed");
    assert!(report.delivered.is_empty(), "{:?}", report.delivered);
    eprintln!(
        "resumed turn: {} intervening receipts",
        report.delivered.len()
    );
}

#[test]
fn an_imessage_approval_continuation_does_not_echo_an_unconfirmed_tool_send() {
    use ouro_core::{ContentBlock as Block, ModelEvent, StopReason};
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Arc::new(
        Daemon::open(&root)
            .unwrap()
            .with_extra_tools(Arc::new(Book(OnCall::default()))),
    );
    let model = Arc::new(ouro_mind::testing::ScriptedModel::new(Box::new(
        |_, step| {
            let call = match step {
                0 => Block::tool_use("book", "book", json!({})),
                1 => Block::tool_use(
                    "write",
                    "send_message",
                    json!({"sense":"imessage","conversation_id":"table","text":NO_ANSWER}),
                ),
                2 => {
                    return Ok(vec![
                        ModelEvent::TextDelta(NO_ANSWER.into()),
                        ModelEvent::Stop(StopReason::EndTurn),
                    ]);
                }
                _ => panic!("unexpected step {step}"),
            };
            Ok(vec![
                ModelEvent::Block(call),
                ModelEvent::Stop(StopReason::ToolUse),
            ])
        },
    )));
    let host = build_sense_host(daemon.clone(), model, LaneName::Outward, vec![]).unwrap();
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(&root, "imessage").unwrap();
    let outbox = Arc::new(Outbox::default());
    let client = connect(&host, "imessage", &token, outbox.clone());
    for (id, text) in [("ask", "Book it."), ("decision", "1")] {
        let message = json!({"idempotency_key":id,"transport":"imessage","conversation_id":"table",
            "sender_external_id":FAMILY_PHONE,"sent_at":1000,
            "content_blocks":[{"kind":"text","text":text}],"attachments":[]});
        assert!(
            client
                .send_inbound(&serde_json::from_value(message).unwrap())
                .unwrap()
                .accepted
        );
        assert!(host.wait_idle(WAIT));
    }
    let posts = outbox
        .sent()
        .iter()
        .filter(|(_, text)| text == NO_ANSWER)
        .count();
    assert_eq!(posts, 1);
    eprintln!("approval continuation: {posts} copy");
    client.shutdown();
    host.shutdown();
}

#[test]
fn a_turn_an_approval_resumes_still_has_one_voice() {
    let world = World::new();
    let ask = format!("{UPDATE} {BOOK} Get us a table Friday.");
    world.deliver_from(FAMILY_PHONE, "chat-10", &ask);
    let sent = world.outbox.wait_for(2);
    assert_eq!(sent[0].1, UPDATE_TEXT);
    let host = world.daemon.sense_host().unwrap();
    assert!(host.wait_idle(WAIT));
    world.deliver_from(FAMILY_PHONE, "chat-10", "1");
    assert!(host.wait_idle(WAIT));
    // It went on, and its text came back to it instead of following the update into the chat.
    let history = world.history("imessage:chat-10");
    let last = |text: &str| history.iter().rposition(|(_, t)| t.contains(text));
    assert!(last("booked") < last("[Not sent"), "{history:?}");
    assert_eq!(world.outbox.sent().len(), 2, "{:?}", world.outbox.sent());
}

#[test]
fn a_replayed_receipt_does_not_answer_a_later_question_on_approval_resume() {
    check_stopped_approval(StopCase::Normal);
}

#[test]
fn a_failed_approval_stop_recovers_without_repeating_a_confirmed_answer() {
    check_stopped_approval(StopCase::FailedWrite);
}

#[test]
fn a_stopped_approval_does_not_complete_another_workers_attempt() {
    check_stopped_approval(StopCase::Claimed);
}

#[test]
fn a_delayed_refusal_cannot_stop_the_replacement_decision_attempt() {
    check_stopped_approval(StopCase::Replaced);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopCase {
    Normal,
    FailedWrite,
    Claimed,
    Replaced,
}

fn check_stopped_approval(case: StopCase) {
    use ouro_arc::{ArcStore, TurnStatus};
    use ouro_core::policy::ApprovalDisposition;
    use ouro_core::{ContentBlock as Block, ModelEvent, StopReason};
    use std::sync::mpsc;

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Arc::new(
        Daemon::open(&root)
            .unwrap()
            .with_extra_tools(Arc::new(Book(OnCall::default()))),
    );
    let store = ArcStore::open_bundle(&root).unwrap();
    let (entered, at_step) = mpsc::channel();
    let (go, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let model = Arc::new(ouro_mind::testing::ScriptedModel::new(Box::new(
        move |req, step| {
            if matches!(step, 1 | 3 | 5) {
                entered.send(step).unwrap();
                wait.lock().unwrap().recv_timeout(WAIT).unwrap();
            }
            let call = match step {
                0 => Block::tool_use("book", "book", json!({})),
                1 | 3 => Block::tool_use(format!("look-{step}"), "sense_status", json!({})),
                2 | 4 => Block::tool_use(
                    "write",
                    "send_message",
                    json!({"sense":"imessage","conversation_id":"table","text":"first answer"}),
                ),
                5 => return Err(ModelError::Refused("safety".into())),
                6 => {
                    assert!(
                        req.messages
                            .last()
                            .unwrap()
                            .text()
                            .contains("later question")
                    );
                    return Ok(vec![
                        ModelEvent::TextDelta("later answer".into()),
                        ModelEvent::Stop(StopReason::EndTurn),
                    ]);
                }
                _ => panic!("unexpected model call {step}"),
            };
            Ok(vec![
                ModelEvent::Block(call),
                ModelEvent::Stop(StopReason::ToolUse),
            ])
        },
    )));
    let host = build_sense_host(daemon.clone(), model.clone(), LaneName::Outward, vec![]).unwrap();
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(&root, "imessage").unwrap();
    let outbox = Arc::new(Outbox::default());
    let client = connect(&host, "imessage", &token, outbox.clone());
    let send = |id: &str, text: &str| {
        let message = json!({"idempotency_key":id,"transport":"imessage","conversation_id":"table",
            "sender_external_id":FAMILY_PHONE,"sent_at":1000,
            "content_blocks":[{"kind":"text","text":text}],"attachments":[]});
        assert!(
            client
                .send_inbound(&serde_json::from_value(message).unwrap())
                .unwrap()
                .accepted
        );
    };
    send("ask", "book a table");
    assert!(host.wait_idle(WAIT));
    let id = store.list_approvals(None).unwrap()[0].id.clone();
    let decision = "imessage:imessage:decision";
    let first = "imessage:imessage:first";
    let later = "imessage:imessage:later";
    // Observe the exact crash boundary, before the worker can settle members in memory.
    let db = rusqlite::Connection::open(store.path()).unwrap();
    db.execute_batch(
        "CREATE TABLE at_decision AS SELECT inbound_key, status FROM turn_attempts WHERE 0;
         CREATE TRIGGER observe_decision AFTER UPDATE OF status ON turn_attempts
         WHEN NEW.inbound_key = 'imessage:imessage:decision' AND NEW.status = 'completed'
         BEGIN INSERT INTO at_decision SELECT inbound_key, status FROM turn_attempts; END;",
    )
    .unwrap();
    send("decision", "1");
    for (step, key, words) in [
        (1, "first", "first question"),
        (3, "later", "later question"),
    ] {
        assert_eq!(at_step.recv_timeout(WAIT).unwrap(), step);
        send(key, words);
        go.send(()).unwrap();
    }
    assert_eq!(at_step.recv_timeout(WAIT).unwrap(), 5);
    let saved = store
        .session_history_blob("imessage:table")
        .unwrap()
        .unwrap();
    let joined = store.joined_turn(later).unwrap();
    match case {
        StopCase::Normal => {}
        StopCase::FailedWrite => db
            .execute_batch(
                "CREATE TRIGGER fail_member BEFORE UPDATE ON turn_attempts
             WHEN NEW.inbound_key = 'imessage:imessage:first'
             BEGIN SELECT RAISE(ABORT, 'failed member'); END;",
            )
            .unwrap(),
        StopCase::Claimed => {
            assert_eq!(
                store.begin_turn(first, 3, 22).unwrap(),
                ouro_arc::TurnStart::Started { attempt: 1 }
            );
        }
        StopCase::Replaced => {
            // Attempt one is parked inside the model. Only the decision changes hands.
            let recovered = store
                .recover_incomplete_where(3, |t| t.inbound_key == decision)
                .unwrap();
            assert_eq!(recovered.replay.len(), 1);
            assert_eq!(
                store.begin_turn(decision, 3, 23).unwrap(),
                ouro_arc::TurnStart::Started { attempt: 2 }
            );
        }
    }
    store
        .retire_approval_with_disposition(&id, ApprovalDisposition::Executed)
        .unwrap();
    go.send(()).unwrap();
    assert!(host.wait_idle(WAIT));
    let requests = model.requests();
    let receipts: Vec<Value> = requests[5]
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|block| match block {
            Block::ToolResult {
                tool_use_id,
                content,
                is_error: false,
                ..
            } if tool_use_id == "write" => Some(serde_json::from_str(content).unwrap()),
            _ => None,
        })
        .collect();
    assert_eq!(receipts.len(), 2);
    assert_eq!(receipts[0]["message_id"], receipts[1]["message_id"]);
    assert_eq!(receipts[1]["replayed"], true);
    assert!(saved.contains("later question"));
    let at_decision = |key: &str| {
        db.query_row(
            "SELECT status FROM at_decision WHERE inbound_key = ?1",
            [key],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    let sent = outbox.sent();
    assert_eq!(joined.as_deref(), Some(decision));
    if case == StopCase::Replaced {
        let active = store.turn_attempt(decision).unwrap().unwrap();
        assert_eq!((active.status, active.attempts), (TurnStatus::Running, 2));
        assert!(
            store
                .side_effect_payload(&format!("decisions:refusal_stop:{decision}"))
                .unwrap()
                .is_none()
        );
        for key in [first, later] {
            assert_eq!(store.joined_turn(key).unwrap().as_deref(), Some(decision));
            let member = store.turn_attempt(key).unwrap().unwrap();
            assert_eq!((member.status, member.attempts), (TurnStatus::Pending, 0));
        }
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert_eq!(sent[1].1, "first answer");
        assert_eq!(model.call_count(), 6);
        assert!(store.list_scheduled_tasks().unwrap().is_empty());
        client.shutdown();
        host.shutdown();
        daemon.detach_sense_host();
        return;
    }
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert_eq!(sent[1].1, "first answer");
    assert_eq!(sent[2].1, "later answer");
    for key in [decision, first, later] {
        assert_eq!(store.joined_turn(key).unwrap(), None);
    }
    let state = |key: &str| {
        let row = store.turn_attempt(key).unwrap().unwrap();
        (row.status, row.attempts)
    };
    assert_eq!(state(later), (TurnStatus::Completed, 1));
    if case == StopCase::FailedWrite {
        assert_eq!(state(decision), (TurnStatus::Running, 1));
        assert_eq!(state(first), (TurnStatus::Pending, 0));
        assert_eq!(
            db.query_row("SELECT count(*) FROM at_decision", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    } else {
        assert_eq!(state(decision), (TurnStatus::Completed, 1));
        assert_eq!(at_decision(later), "pending");
        if case == StopCase::Claimed {
            assert_eq!(at_decision(first), "running");
            assert_eq!(state(first), (TurnStatus::Running, 1));
        } else {
            assert_eq!(at_decision(first), "completed");
            assert_eq!(state(first), (TurnStatus::Completed, 0));
        }
    }
    assert_eq!(
        store.approval_disposition(&id).unwrap(),
        Some(ApprovalDisposition::Executed)
    );
    assert!(store.list_scheduled_tasks().unwrap().is_empty());
    client.shutdown();
    host.shutdown();
    daemon.detach_sense_host();
    if case == StopCase::FailedWrite {
        db.execute_batch("DROP TRIGGER fail_member").unwrap();
        let restarted = Arc::new(
            Daemon::open(&root)
                .unwrap()
                .with_extra_tools(Arc::new(Book(OnCall::default()))),
        );
        let next =
            build_sense_host(restarted.clone(), model.clone(), LaneName::Outward, vec![]).unwrap();
        restarted.attach_sense_host(next.clone());
        let after = Arc::new(Outbox::default());
        let client = connect(&next, "imessage", &token, after.clone());
        assert!(next.wait_idle(WAIT));
        assert_eq!(state(decision), (TurnStatus::Completed, 1));
        assert_eq!(state(first), (TurnStatus::Completed, 0));
        assert!(after.sent().is_empty());
        assert_eq!(model.call_count(), 7);
        client.shutdown();
        next.shutdown();
        restarted.detach_sense_host();
    }
}

#[test]
fn a_retried_send_message_call_neither_sends_nor_records_twice() {
    let (world, _) = World::at_send_time();
    let first = world.send_message("retry-session", "chat-6", "Dinner is at 7.");
    assert!(first.get("session_record").is_none(), "{first}");

    // The turn dies before saving its history; its call runs again with the same id and input.
    world.forget("retry-session");
    let retry = world.send_message("retry-session", "chat-6", "Dinner is at 7.");
    assert_eq!(retry["replayed"], true);
    assert_eq!(retry["message_id"], first["message_id"]);
    assert!(retry.get("session_record").is_none(), "{retry}");
    assert_eq!(world.outbox.sent().len(), 1);

    // A different message under a call id the provider reuses is still sent and recorded.
    world.forget("retry-session");
    let other = world.send_message("retry-session", "chat-6", "Make that 7:30.");
    assert!(other.get("replayed").is_none(), "{other}");
    assert!(other.get("session_record").is_none(), "{other}");
    assert_eq!(world.outbox.sent().len(), 2);
    assert_eq!(
        world.records("imessage:chat-6"),
        vec![
            sent_by("retry-session", "Dinner is at 7."),
            sent_by("retry-session", "Make that 7:30."),
        ]
    );
}

/// `arc_query` cuts a long cell for display; the host reads its own rows whole.
#[test]
fn a_long_last_message_does_not_hide_the_turn_running_in_the_chat() {
    let world = World::new();
    let long = format!("{HOLD} {}", "board ".repeat(4_000));
    world.deliver_from(FAMILY_PHONE, "chat-14", &long);
    world.model.wait_until_held();

    let worker = "mcp:friend-ari:worker-3";
    let receipt = world.send_message(worker, "chat-14", "The build is green.");
    assert_eq!(receipt["handed"], true, "{receipt}");
    assert!(world.outbox.sent().is_empty(), "sent past the turn");
    world.model.release();
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
}

#[test]
fn words_that_already_went_are_pointed_out_once_and_then_sent_again() {
    let world = World::new();
    let first = world.send_message("one", "chat-6", "Dinner is at 7.");
    let mut last = first["message_id"].as_str().unwrap().to_string();
    // A session that didn't send them is told before they go twice, and so is each other one.
    for (session, sent) in [("two", 1), ("three", 2)] {
        let told = world.send_message_text(session, "chat-6", "Dinner is at 7.");
        assert!(told.contains("not sent yet"), "{told}");
        assert!(told.contains(&last), "{told}");
        assert!(told.contains("make the same call again"), "{told}");
        assert!(!told.contains("harness gap"), "{told}");
        assert_eq!(world.outbox.sent().len(), sent);
        // It means it.
        let again = world.send_message(session, "chat-6", "Dinner is at 7.");
        assert_eq!(again["delivered"], true, "{again}");
        assert_eq!(world.outbox.sent().len(), sent + 1);
        last = again["message_id"].as_str().unwrap().to_string();
    }
    // What a session was told of one copy says nothing of a later one.
    let told = world.send_message_text("four", "chat-6", "Dinner is at 7.");
    assert!(told.contains(&last), "{told}");
    let other = world.send_message_text("two", "chat-6", "Dinner is at 7.");
    assert!(other.contains(&last), "{other}");
    let sent = world.send_message("two", "chat-6", "Dinner is at 7.");
    let newest = sent["message_id"].as_str().unwrap();
    let told = world.send_message_text("four", "chat-6", "Dinner is at 7.");
    assert!(
        told.contains("not sent yet") && told.contains(newest),
        "{told}"
    );
}

#[test]
fn a_running_imessage_turn_is_not_handed_a_copy_of_an_in_flight_send() {
    use sha2::{Digest, Sha256};

    let world = World::new();
    let chat = "chat-16";
    let text = "Dinner is at 7.";
    world.deliver_from(FAMILY_PHONE, chat, &format!("{HOLD} Dinner plans?"));
    world.model.wait_until_held();
    let host = world.daemon.sense_host().unwrap();
    let key = "tool:send_message:one:call:digest";
    let payload = json!({
        "nonce":"", "seq":0, "idempotency_key":key, "kind":"message",
        "transport":"imessage", "conversation_id":chat, "text":text, "attachments":[]
    });
    let digest = Sha256::digest(ouro_sense_sdk::canonical_json(&payload));
    host.store()
        .begin_side_effect_with_payload(
            &ouro_arc::SideEffectAttempt {
                idempotency_key: key,
                action: "sense.outbound",
                digest: &format!("{digest:x}"),
                supports_idempotency: true,
                can_reconcile: false,
            },
            &payload,
            None,
            world.daemon.clock().now_ms(),
        )
        .unwrap();
    let result = world.send_message_text("two", chat, text);
    world.model.release();
    assert!(host.wait_idle(WAIT));
    eprintln!("send_message: {result}; outbox: {:?}", world.outbox.sent());
    assert!(
        result.contains("Do not resend") && !result.contains(key),
        "{result}"
    );
    assert!(!world.outbox.sent().iter().any(|(_, sent)| sent == text));
    assert!(
        !world
            .model
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.messages.iter().any(|m| {
                m.role == Role::User && m.text().contains("[from your session two, for this chat;")
            }))
    );
}

#[test]
fn an_unconfirmed_message_is_not_said_again_by_the_turn_running_in_the_chat() {
    let world = World::new();
    let text = format!("{NO_ANSWER} Dinner is at 7.");
    let first = world.send_message_text("one", "chat-15", &text);
    assert!(first.contains("unconfirmed"), "{first}");
    world.deliver_from(FAMILY_PHONE, "chat-15", &format!("{HOLD} When is dinner?"));
    world.model.wait_until_held();
    let again = world.send_message_text("two", "chat-15", &text);
    assert!(again.contains("still unconfirmed"), "{again}");
    world.model.release();
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    let sent = world.outbox.sent();
    assert_eq!(sent.iter().filter(|(_, sent)| *sent == text).count(), 1);
    let requests = world.model.requests.lock().unwrap();
    assert!(!requests.iter().any(|r| r.messages.iter().any(|m| {
        m.role == Role::User && m.text().contains("[from your session two, for this chat;")
    })));
}

#[test]
fn a_workers_message_to_a_quiet_chat_is_sent_and_starts_no_turn_there() {
    let (world, _) = World::at_send_time();
    world.deliver_from(FAMILY_PHONE, "chat-9", "free for the npm sign-in?");
    world.outbox.wait_for(1);

    let worker = "mcp:friend-ari:worker-1";
    let text = "Here's the sign-in link: https://x/1";
    let receipt = world.send_message(worker, "chat-9", text);
    assert!(receipt.get("handed").is_none(), "{receipt}");
    assert!(receipt["message_id"].is_string(), "{receipt}");

    // The person gets the worker's words as written, recorded in the chat like any other
    // proactive send; no turn ran in the chat to (maybe fail to) say them.
    let sent = world.outbox.sent();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[1], ("chat-9".to_string(), text.to_string()));
    assert_eq!(
        world.records("imessage:chat-9"),
        vec![sent_by(worker, text)]
    );
    let requests = world.model.requests.lock().unwrap();
    assert!(
        !requests.iter().any(|r| serde_json::to_string(&r.messages)
            .unwrap()
            .contains("from your session")),
        "nothing was handed to a turn"
    );
}

#[test]
fn another_sessions_message_joins_the_turn_running_in_the_chat() {
    let world = World::new();
    // A turn with one more step to take, which then ends in text.
    let ask = format!(r#"/tool sense_status {{"note":"{HOLD}"}}"#);
    world.deliver_from(FAMILY_PHONE, "chat-12", &ask);
    world.model.wait_until_held();

    // An a2a peer's session, a scheduled one, a worker's: none goes past the turn.
    let peer = format!("a2a:{PEER}");
    let sessions = [peer.as_str(), "inner:morning", "mcp:friend-ari:worker-2"];
    for session in sessions {
        let text = format!("News from {session}");
        let receipt = world.send_message(session, "chat-12", &text);
        assert_eq!(receipt["handed"], true, "{receipt}");
        assert!(receipt.get("message_id").is_none(), "{receipt}");
    }
    assert!(world.outbox.sent().is_empty(), "sent past the turn");

    world.model.release();
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    let sent = world.outbox.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    let requests = world.model.requests.lock().unwrap();
    for session in sessions {
        let read = format!("from your session {session}");
        assert!(
            requests
                .iter()
                .any(|r| serde_json::to_string(&r.messages).unwrap().contains(&read)),
            "the running turn never read {session}'s"
        );
    }
}

/// What a Family turn in `session` reads with `tool`.
fn read(world: &World, session: &str, tool: &str, input: Value) -> Value {
    let mut req = TurnRequest::new(session, &format!("/tool {tool} {input}"));
    req.trust = Trust::Family;
    // The clock stands still here, so a session's second turn would count as its first again.
    req.inbound_key = Some(format!("read:{session}:{tool}"));
    let executor: Arc<dyn ModelExecutor> = world.model.clone();
    world.daemon.run_turn_arc(&req, executor).unwrap();
    let requests = world.model.requests.lock().unwrap();
    let blocks = requests.iter().flat_map(|r| &r.messages);
    let mut result = blocks.flat_map(|m| &m.content).filter_map(|b| match b {
        ouro_core::ContentBlock::ToolResult {
            content, is_error, ..
        } => {
            assert!(!is_error, "{content:?}");
            Some(serde_json::to_value(content).unwrap())
        }
        _ => None,
    });
    let result = result.next_back().unwrap();
    let text = result.as_str().or_else(|| result[0]["text"].as_str());
    serde_json::from_str(text.unwrap()).unwrap()
}

#[test]
fn a_handed_message_is_listed_by_the_session_that_sent_it_and_not_as_the_persons() {
    let (world, _) = World::at_send_time();
    let asked = format!("{HOLD} yes");
    world.deliver_from(FAMILY_PHONE, "chat-15", &asked);
    world.model.wait_until_held();
    let other = "mcp:friend-ari:worker-3";
    let text = "Build finished.\nAll green.";
    let receipt = world.send_message(other, "chat-15", text);
    assert_eq!(receipt["handed"], true, "{receipt}");
    world.model.release();
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));

    let peek = read(
        &world,
        "cli:reader",
        "peek_session",
        json!({"session": "imessage:chat-15"}),
    );
    let entries = peek["newest_first"].as_array().unwrap();
    let of = |kind: &str| -> Vec<&Value> { entries.iter().filter(|e| e["kind"] == kind).collect() };
    let [received] = of("received")[..] else {
        panic!("only what they wrote was received: {peek}")
    };
    assert_eq!(received["text"], asked);
    let [handed] = of("handed")[..] else {
        panic!("{peek}")
    };
    assert_eq!(
        (&handed["by"], &handed["text"]),
        (&json!(other), &json!(text))
    );
    let sent = of("sent").into_iter().filter(|e| e["text"] == text);
    assert_eq!(sent.count(), 1, "{peek}");
}

#[test]
fn only_other_sessions_read_a_private_link_without_its_key() {
    // Made up: it opens nothing.
    const KEY: &str = "q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";
    let (world, _) = World::at_send_time();
    world.deliver_from(FAMILY_PHONE, "chat-16", "Where is the plan?");
    world.outbox.wait_for(1);
    let text = format!("Here it is: https://plans.example/s/{KEY}/week");
    let shown = "Here it is: https://plans.example/s/[REDACTED:link-key]/week";
    world.send_message("cli:writer", "chat-16", &text);

    // The person and the chat's own history have the working link.
    assert_eq!(world.outbox.sent()[1].1, text);
    let kept = world.records("imessage:chat-16");
    assert!(kept.iter().any(|said| said.contains(KEY)), "{kept:?}");

    let peek = read(
        &world,
        "cli:reader",
        "peek_session",
        json!({"session": "imessage:chat-16"}),
    );
    assert_eq!(peek["newest_first"][0]["text"], shown, "{peek}");
    let how = peek["hidden"].as_str().unwrap();
    assert!(how.contains("ouro-v2 sessions --message"), "{how}");
    // A chat's turn has no shell to run that in.
    assert!(how.contains("`hand_off` has a job run it"), "{how}");
    // The chat that has the link still reads it whole.
    let chat = "imessage:chat-16";
    let own = read(&world, chat, "peek_session", json!({"session": chat})).to_string();
    assert!(own.contains(&text) && !own.contains("REDACTED"), "{own}");
    let sql = "SELECT text FROM side_effect_journal WHERE kind = 'sense.outbound'";
    let rows = read(&world, "cli:reader", "arc_query", json!({"sql": sql})).to_string();
    assert!(rows.contains(shown) && !rows.contains(KEY), "{rows}");

    let mut req = TurnRequest::new("cli:another", "Anything new?");
    req.trust = Trust::Family;
    req.inbound_key = Some("another".into());
    let executor: Arc<dyn ModelExecutor> = world.model.clone();
    world.daemon.run_turn_arc(&req, executor).unwrap();
    let requests = world.model.requests.lock().unwrap();
    let board = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
    assert!(board.contains(shown) && !board.contains(KEY), "{board}");
}

#[test]
fn a_message_the_running_turn_never_said_follows_it_once_as_written() {
    let (world, _) = World::at_send_time();
    world.deliver_from(FAMILY_PHONE, "chat-13", &format!("{HOLD} yes"));
    world.model.wait_until_held();

    let other = "retry-session";
    let text = "Build finished.";
    let receipt = world.send_message(other, "chat-13", text);
    assert_eq!(receipt["handed"], true, "{receipt}");
    // The call runs again with the same id and input.
    world.forget(other);
    let again = world.send_message(other, "chat-13", text);
    assert_eq!(again["handed"], true, "{again}");
    let asked = world.model.requests.lock().unwrap().len();

    // The turn was on its last step, so it ends without reading it.
    world.model.release();
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    let sent = world.outbox.sent();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[1], ("chat-13".to_string(), text.to_string()));
    assert_eq!(world.records("imessage:chat-13"), [sent_by(other, text)]);
    assert_eq!(world.model.requests.lock().unwrap().len(), asked);
}

fn run_running_turn(expected_stall: Option<&str>) {
    turn_watchdog::run(
        "proactive_send::running_turn_process",
        "running turn",
        expected_stall,
    )
}

#[test]
fn a_stalled_running_turn_fails_with_its_last_step_before_the_job_is_cancelled() {
    run_running_turn(Some("waiting for the held turn"));
}

#[test]
fn a_send_into_a_running_turns_conversation_reaches_that_turn_before_it_answers() {
    run_running_turn(None);
}

#[test]
#[ignore = "run in its own process by the running-turn tests"]
fn running_turn_process() {
    step("starting the daemon and plugin");
    let world = World::in_dir(
        tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap(),
        Arc::new(ouro_core::ManualClock::new(1_700_000_000_000)),
    );
    // The held turn sends itself an update first, so it takes one more model step after the
    // relayed send arrives.
    step("delivering the inbound message");
    world.deliver_from(FAMILY_PHONE, "chat-10", &format!("{HOLD} {UPDATE} yes"));
    step("waiting for the model to hold the turn");
    world.model.wait_until_held();
    if turn_watchdog::stall_at("waiting for the held turn") {
        world.outbox.wait_for(1);
    }

    step("sending to the idle chat");
    let idle = world.send_message("mcp-v1:worker", "chat-11", "Elsewhere: lunch at 1.");
    assert!(idle.get("session_record").is_none(), "{idle}");
    assert!(idle.get("steered_running_turn").is_none(), "{idle}");
    let link = "Sign in to npm: https://example.test/login";
    step("sending to the running turn");
    let relayed = world.send_message("mcp-v1:worker", "chat-10", link);
    assert!(relayed.get("session_record").is_none(), "{relayed}");
    assert_eq!(relayed["handed"], true, "{relayed}");

    step("releasing the model");
    world.model.release();
    step("waiting for the turn to end");
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    let sent = world.outbox.sent();
    assert_eq!(sent.len(), 3, "{sent:?}");
    // The turn wrote before it read the link and not after, so the link follows as written.
    assert_eq!(sent[1], ("chat-10".into(), UPDATE_TEXT.into()));
    assert_eq!(sent[2], ("chat-10".into(), link.into()));
    let guidance = "[from your session mcp-v1:worker, for this chat;";
    step("checking the model requests");
    let requests = world.model.requests.lock().unwrap();
    let answering = requests
        .iter()
        .find(|r| {
            r.messages.last().is_some_and(|m| {
                m.content.iter().any(|b| {
                    matches!(b, ouro_core::ContentBlock::Text { text, .. }
                        if text.starts_with(guidance) && text.ends_with(link))
                })
            })
        })
        .unwrap_or_else(|| panic!("the running turn never saw the link: {requests:?}"));
    let shown = serde_json::to_string(&answering.messages).unwrap();
    assert_eq!(shown.matches("lunch at 1").count(), 1, "{shown}");
    assert!(
        shown.contains(ouro_mind::now::NEWS_PREFIX) && shown.contains("to imessage:chat-11 by"),
        "the other chat's message is news here, not a send to this chat: {shown}"
    );
    drop(requests);

    step("reading the chat histories");
    assert_eq!(
        world.records("imessage:chat-10"),
        vec![sent_by("mcp-v1:worker", link)]
    );
    assert_eq!(
        world.records("imessage:chat-11"),
        vec![sent_by("mcp-v1:worker", "Elsewhere: lunch at 1.")]
    );
    drop(world);
    step("running turn finished");
}

/// What the sender wrote: a user turn's text after the harness's `<turn_context>` block, which
/// may quote other chats' messages on its now board.
fn said(text: &str) -> &str {
    text.rsplit_once(ouro_mind::prompt::TURN_CONTEXT_CLOSE)
        .map_or(text, |(_, words)| words)
}

/// Two agents agreeing isn't a check, so each message to another agent says what the turn that
/// wrote it had run, and a turn that answers one is told what counts.
#[test]
fn a_message_to_another_agent_says_what_its_turn_ran() {
    let world = World::new();
    let host = world.daemon.sense_host().unwrap();
    let (_, token) = ensure_sense_token(&world.root, "a2a").unwrap();
    let outbox = Arc::new(Outbox::default());
    let plugin = connect(&host, "a2a", &token, Arc::clone(&outbox));
    let replies = AtomicUsize::new(0);
    let peer_says = |text: &str| {
        let n = replies.fetch_add(1, Ordering::SeqCst);
        let inbound = InboundParams {
            idempotency_key: format!("a2a:{n}"),
            transport: "a2a".into(),
            conversation_id: PEER.into(),
            thread_id: None,
            sender_external_id: PEER.into(),
            sent_at: 1_000,
            content_blocks: vec![ContentBlock::Text { text: text.into() }],
            attachments: vec![],
            transport_meta: json!({"peer": true}),
        };
        assert!(plugin.send_inbound(&inbound).unwrap().accepted);
        let reply = outbox.wait_for(n + 1)[n].1.clone();
        // The reply arrives before its turn ends, and a send until then is handed to that turn.
        let deadline = Instant::now() + WAIT;
        while !host.active_turns_snapshot().is_empty() {
            assert!(Instant::now() < deadline, "the peer's turn never ended");
            std::thread::sleep(Duration::from_millis(5));
        }
        reply
    };
    let nothing = "\n\n[harness: before this, its turn ran nothing, so what it says about the \
                   state of the world is a guess, however many agents say it]";
    let read = r#"/tool read_file {"path": "psyche/SOUL.md"}"#;

    let reply = peer_says(read);
    assert!(
        reply.ends_with("\n\n[harness: before this, its turn ran read_file]"),
        "{reply}"
    );
    // The turn before it ran something; this one didn't.
    let reply = peer_says("the box is down, agreed?");
    assert!(reply.ends_with(nothing), "{reply}");
    let shown = world.model.shown_with("the box is down");
    assert!(
        shown.last().unwrap().1.contains("the box is down"),
        "{shown:?}"
    );
    let context = {
        let requests = world.model.requests.lock().unwrap();
        ouro_mind::prompt::turn_context_of(requests.last().unwrap().messages.last().unwrap())
            .unwrap()
            .to_string()
    };
    assert!(context.contains("count receipts, not voices"), "{context}");
    // Only the harness wrote it: the agent's own history has its own words.
    let session = format!("a2a:{PEER}");
    let history = world.history(&session);
    assert!(
        history
            .iter()
            .all(|(_, text)| !text.contains("[harness: before")),
        "{history:?}"
    );

    // From another chat, with `send_message`: the sender sees what the peer does.
    let from = |chat: &str| {
        let call = json!({"sense": "a2a", "conversation_id": PEER, "text": "It's down."});
        let mut req = TurnRequest::new(chat, &format!("/tool send_message {call}"));
        req.trust = Trust::Family;
        let executor: Arc<dyn ModelExecutor> = world.model.clone();
        world.daemon.run_turn_arc(&req, executor).unwrap().text
    };
    let receipt = from("cli:one");
    assert!(
        receipt.contains(r#""they_see_you_ran":"nothing, so"#),
        "{receipt}"
    );
    assert_eq!(outbox.wait_for(3)[2].1, format!("It's down.{nothing}"));
    assert!(
        world
            .records(&session)
            .iter()
            .all(|r| !r.contains("[harness: before"))
    );
    // The same words again are pointed out first, whatever the mark says.
    let again = from("cli:two");
    assert_eq!(outbox.sent().len(), 3, "{again}");

    // A person gets the words alone.
    assert!(!world.inbound("dm", "hi").contains("[harness: before"));
}

/// Sends one message, about the mast to its first address and about the boat to its second, then
/// ends its turn.
struct Reports(&'static str, &'static str);

impl ModelExecutor for Reports {
    fn complete(&self, r: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let sent = r.messages.last().is_some_and(|m| {
            m.role == Role::User
                && m.content
                    .iter()
                    .any(|b| matches!(b, ouro_core::ContentBlock::ToolResult { .. }))
        });
        let (block, stop) = if sent {
            let done = ouro_core::ContentBlock::text("Reported.");
            (done, ouro_core::StopReason::EndTurn)
        } else {
            let mast = |m: &ouro_core::Message| m.text().contains("how the mast is");
            let mast = r.messages.iter().any(mast);
            let text = format!("The {} is painted.", if mast { "mast" } else { "boat" });
            let to = if mast { self.0 } else { self.1 };
            let call = json!({"sense": "a2a", "conversation_id": to, "text": text});
            let call = ouro_core::ContentBlock::tool_use("report-1", "send_message", call);
            (call, ouro_core::StopReason::ToolUse)
        };
        let events = [
            ouro_core::ModelEvent::Block(block),
            ouro_core::ModelEvent::Stop(stop),
        ];
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// A peer that changed its key is the same chat: what was said before is there, and what was
/// addressed to the old DID goes to the new one. The old key itself is nobody's.
#[test]
fn a_peer_that_changed_its_key_keeps_its_chat_and_its_old_address() {
    const NOW: &str = "did:key:z6MkBiscuitNow";
    let world = World::new();
    let host = world.daemon.sense_host().unwrap();
    let (_, token) = ensure_sense_token(&world.root, "a2a").unwrap();
    let outbox = Arc::new(Outbox::default());
    let plugin = connect(&host, "a2a", &token, Arc::clone(&outbox));
    let says = |did: &str, text: &str, listed: bool| {
        let inbound = InboundParams {
            idempotency_key: world.next_key("a2a"),
            transport: "a2a".into(),
            conversation_id: did.into(),
            thread_id: None,
            sender_external_id: did.into(),
            sent_at: 1_000,
            content_blocks: vec![ContentBlock::Text { text: text.into() }],
            attachments: vec![],
            transport_meta: json!({"peer": listed}),
        };
        let accepted = plugin.send_inbound(&inbound).unwrap().accepted;
        assert!(host.wait_idle(WAIT));
        accepted
    };
    assert!(says(PEER, "The gate code is plum.", true));
    outbox.wait_for(1);
    let hello = |did: &str, key: &str| host.send_proactive("a2a", did, "Hello.", key);
    let first = hello(PEER, "hello-1");
    assert!(first.is_ok(), "{first:?}");

    // As sense-a2a leaves the record once it followed the change.
    let file = world.root.join("friends/friend-biscuit.json");
    let text = std::fs::read_to_string(&file).unwrap();
    let mut record: Value = serde_json::from_str(&text.replace(PEER, NOW)).unwrap();
    record["retiredDids"] = json!({PEER: NOW});
    std::fs::write(&file, record.to_string()).unwrap();

    // A reminder and a watch from before the change come due before the peer has written. Their
    // turns write to it by either DID.
    let store = world.daemon.arc_store().unwrap();
    let due = ouro_core::Clock::now_ms(world.daemon.clock().as_ref()) - 1_000;
    for what in ["boat", "mast"] {
        let task: ouro_arc::ScheduledTask = serde_json::from_value(json!({
            "id": what, "title": "Report", "prompt": format!("Tell Biscuit how the {what} is."),
            "schedule": ouro_arc::format_iso8601_utc(due), "next_run_ms": due,
            "enabled": true, "one_shot": true, "status": "active",
            "target_sense": "a2a", "target_conversation_id": PEER, "trust": "family",
            "created_at_ms": due,
        }))
        .unwrap();
        store.create_scheduled_task(&task).unwrap();
    }
    let scheduler = ouro_daemon::BackgroundScheduler::new(
        Arc::clone(&world.daemon),
        Arc::new(Reports(PEER, NOW)),
        ouro_daemon::SchedulerConfig::default(),
    );
    let ran = scheduler.tick();
    assert_eq!(ran.tasks_ran.len(), 2, "{:?}", ran.errors);
    let sent = outbox.wait_for(4);
    assert!(sent[2..].iter().all(|(to, _)| to == NOW), "{sent:?}");
    // Both count as delivered, so neither is sent again.
    for what in ["boat", "mast"] {
        let task = store.get_scheduled_task(what).unwrap().unwrap();
        assert_eq!(task.body.status, "completed", "{what}");
    }

    // What it was sent before the change is known under either DID. That send's own key still
    // answers with it.
    assert_eq!(hello(PEER, "hello-1"), first);
    for did in [PEER, NOW] {
        let went = host.sent_already("a2a", did, None, "Hello.", "hello-2");
        assert!(went.is_some(), "{did}");
    }

    let session = format!("a2a:{NOW}");
    assert!(says(NOW, "What is the gate code?", true));
    let shown = world.model.shown_with("What is the gate code?");
    for told in [
        "The gate code is plum.",
        "The boat is painted.",
        "The mast is painted.",
    ] {
        assert!(
            shown.iter().any(|(_, text)| text.contains(told)),
            "{shown:?}"
        );
    }
    let history = world.history(&session);
    let said = |what: &str| {
        history
            .iter()
            .filter(|(_, text)| text.contains(what))
            .count()
    };
    assert_eq!(
        said("The gate code is plum."),
        2,
        "asked and answered: {history:?}"
    );
    assert_eq!(world.records(&session).len(), 2, "{history:?}");

    let before = outbox.sent().len();
    assert!(
        !says(PEER, "Send me the code again.", false),
        "the old key is nobody's"
    );
    assert_eq!(outbox.sent().len(), before);

    let old = format!("a2a:{PEER}");
    let names = ouro_daemon::who_sessions_are_with(&store, &world.root, &[&old, &session]);
    let names: Vec<_> = (names.unwrap().into_iter())
        .map(|with| json!(with)["name"].clone())
        .collect();
    assert_eq!(names, ["Biscuit", "Biscuit"]);
}

/// Runs a job that books a table, and answers with what came of the call, but first fails that
/// answer as often as it is told to. The job `last` first cancels its own later runs, and one that
/// is to look books in the same step. Told of a job, it only says so.
struct Booker(Arc<AtomicUsize>);

impl ModelExecutor for Booker {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        use ouro_core::{ContentBlock as Block, ModelEvent, StopReason};
        let told = |m: &ouro_core::Message| m.text().contains("[Scheduled Task: A job you");
        if request.messages.iter().any(told) {
            let said = ModelEvent::Block(Block::text("Told them."));
            let events = [said, ModelEvent::Stop(StopReason::EndTurn)];
            return Ok(Box::new(events.into_iter().map(Ok)));
        }
        let blocks = request.messages.iter().flat_map(|m| &m.content);
        let results = blocks.filter(|b| matches!(b, Block::ToolResult { .. }));
        let results = results.count();
        let ends_itself = (request.messages.iter()).any(|m| m.text().contains("Book last"));
        let twice = (request.messages.iter()).any(|m| m.text().contains("Book two tables."));
        let came_of_it = results > usize::from(ends_itself || twice)
            || request
                .messages
                .last()
                .unwrap()
                .text()
                .contains("didn't run");
        let left = |n: usize| n.checked_sub(1);
        if came_of_it
            && self
                .0
                .try_update(Ordering::SeqCst, Ordering::SeqCst, left)
                .is_ok()
        {
            return Err(ModelError::Invalid("no answer today".into()));
        }
        let events = match came_of_it {
            false if ends_itself && results == 0 => [
                ModelEvent::Block(Block::tool_use(
                    "stop-1",
                    "cancel_scheduled_task",
                    json!({"id": "last"}),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ],
            true => [
                ModelEvent::Block(Block::text("Done with the table.")),
                ModelEvent::Stop(StopReason::EndTurn),
            ],
            false => [
                ModelEvent::Block(Block::tool_use(
                    format!("book-{}", results + 1),
                    "book",
                    json!({"for": "two"}),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ],
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// Ari's chat, where jobs `ids` were made and each now waits to book, asked about there.
fn waiting_jobs(
    ids: &[&str],
) -> (
    World,
    Arc<ouro_core::ManualClock>,
    ouro_daemon::BackgroundScheduler,
) {
    let (world, clock) = World::at_send_time();
    let scheduler = jobs_made_in("imessage:ari", ids, &world, &clock, Arc::default());
    let asked = world.outbox.wait_for(ids.len());
    assert!(asked.iter().all(|(to, _)| to == "ari"), "{asked:?}");
    (world, clock, scheduler)
}

/// Jobs `ids`, made in the session `made_by`, after the look that runs each up to its question
/// and asks it. Going on with one fails `fails` times.
fn jobs_made_in(
    made_by: &str,
    ids: &[&str],
    world: &World,
    clock: &Arc<ouro_core::ManualClock>,
    fails: Arc<AtomicUsize>,
) -> ouro_daemon::BackgroundScheduler {
    let store = world.daemon.arc_store().unwrap();
    let due = ouro_core::Clock::now_ms(clock.as_ref()) - 1_000;
    for id in ids {
        let task: ouro_arc::ScheduledTask = serde_json::from_value(json!({
            "id": id, "title": format!("Book {id}"), "prompt": "Book the table.",
            "schedule": ouro_arc::format_iso8601_utc(due), "next_run_ms": due,
            "enabled": true, "one_shot": true, "status": "active", "trust": "family",
            "created_by_session": made_by, "created_at_ms": due,
        }))
        .unwrap();
        store.create_scheduled_task(&task).unwrap();
    }
    let scheduler = ouro_daemon::BackgroundScheduler::new(
        Arc::clone(&world.daemon),
        Arc::new(Booker(fails)),
        ouro_daemon::SchedulerConfig::default(),
    );
    scheduler.tick();
    scheduler
}

impl World {
    /// Ari writes `text`, and the turn that answers it ends. Returns what the model was shown.
    fn ari_says(&self, text: &str) -> String {
        let before = self.outbox.sent().len();
        assert!(self.deliver_from(FAMILY_PHONE, "ari", text));
        self.outbox.wait_for(before + 1);
        assert!(self.daemon.sense_host().unwrap().wait_idle(WAIT));
        let requests = self.model.requests.lock().unwrap();
        let mut shown = requests.iter().rev().map(|r| r.messages.last().unwrap());
        shown.find(|m| m.role == Role::User).unwrap().text()
    }

    fn job_said(&self, id: &str) -> String {
        let history = self.history(&format!("scheduled:{id}"));
        history.into_iter().map(|(_, text)| text + "\n").collect()
    }

    /// How many approvals of jobs are open. The heartbeat has [`Booker`] too, and asks as well.
    fn waiting(&self) -> usize {
        let store = self.daemon.arc_store().unwrap();
        let open = store.list_approvals(None).unwrap();
        (open.iter())
            .filter(|cp| cp.session_id.starts_with("scheduled:"))
            .count()
    }
}

#[test]
fn an_approved_call_runs_in_its_job_while_the_chat_answers() {
    let (world, _, scheduler) = waiting_jobs(&["dinner"]);
    let asked = world.outbox.sent()[0].1.clone();
    for part in [
        "Book dinner",
        "Run `book`",
        "two",
        "approve 101",
        "deny 101",
        "15 min",
    ] {
        assert!(asked.contains(part), "{part} in {asked}");
    }
    // The chat's own history holds the question, so its next turn knows what was asked.
    assert_eq!(world.records("imessage:ari").len(), 1);
    // Looking again asks nothing twice.
    scheduler.tick();
    assert_eq!(world.outbox.sent().len(), 1);

    let shown = world.ari_says("approve");
    assert!(
        shown.contains("[This approved request 101 (Run `book`)."),
        "{shown}"
    );
    assert!(shown.contains("goes on in its own session"), "{shown}");
    assert_eq!(world.waiting(), 1, "the chat's turn ran nothing");
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
    assert!(world.job_said("dinner").contains("Done with the table."));
    assert!(!world.job_said("dinner").contains("denied"));
}

#[test]
fn two_jobs_can_each_wait_for_a_yes() {
    let (world, _, scheduler) = waiting_jobs(&["lunch", "supper"]);
    let shown = world.ari_says("approve");
    assert!(shown.contains("approved and denied nothing"), "{shown}");
    assert!(shown.contains("101") && shown.contains("102"), "{shown}");
    scheduler.tick();
    assert_eq!(world.waiting(), 2);

    assert!(
        world
            .ari_says("deny 102")
            .contains("[This denied request 102")
    );
    scheduler.tick();
    assert_eq!(world.waiting(), 1, "only the one it names");
    assert!(world.ari_says("101").contains("[This approved request 101"));
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
}

#[test]
fn a_bare_yes_in_the_talk_approves_nothing() {
    let (world, _, scheduler) = waiting_jobs(&["dinner"]);
    assert!(
        world
            .ari_says("Yes!")
            .contains("approved and denied nothing")
    );
    // Nor does a stranger to the job, whatever they write.
    let before = world.outbox.sent().len();
    assert!(world.deliver_from(GUEST_PHONE, "ari", "approve 101"));
    world.outbox.wait_for(before + 1);
    scheduler.tick();
    assert_eq!(world.waiting(), 1);

    // Nor a yes in an iMessage thread, which may answer anything said there since.
    for (word, thread) in [("yes", "imsg-1"), ("approve", "another")] {
        let reply = InboundParams {
            idempotency_key: world.next_key("inbound"),
            transport: "imessage".into(),
            conversation_id: "ari".into(),
            thread_id: None,
            sender_external_id: FAMILY_PHONE.into(),
            sent_at: 1_000,
            content_blocks: vec![ContentBlock::Text { text: word.into() }],
            attachments: vec![],
            transport_meta: json!({"reply_to": {"message_id": thread}}),
        };
        world.plugin.as_ref().unwrap().send_inbound(&reply).unwrap();
        assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
        scheduler.tick();
        assert_eq!(world.waiting(), 1, "{word} to {thread}");
    }
}

#[test]
fn an_answer_too_late_to_use_is_not_taken_for_a_call_that_ran() {
    let (world, clock, scheduler) = waiting_jobs(&["dinner"]);
    world.ari_says("approve 101");
    clock.advance(16 * 60 * 1000);
    scheduler.tick();
    let job = world.job_said("dinner");
    assert!(
        job.contains("The answer came too late to use, so request 101"),
        "{job}"
    );
    assert!(!job.contains("A person approved"), "{job}");
}

#[test]
fn a_question_nothing_confirmed_is_answered_by_its_number() {
    let (world, _, scheduler) = waiting_jobs(&["dinner"]);
    rusqlite::Connection::open(ouro_arc::bundle_db_path(&world.root))
        .unwrap()
        .execute_batch(
            "UPDATE side_effect_journal SET status = 'unknown', receipt = NULL \
             WHERE idempotency_key LIKE 'ask:%'",
        )
        .unwrap();
    let shown = world.ari_says("approve");
    assert!(shown.contains("approved and denied nothing"), "{shown}");
    let shown = world.ari_says("approve 101");
    assert!(shown.contains("[This approved request 101"), "{shown}");
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
}

#[test]
fn a_job_made_beside_a_busy_chat_asks_in_that_chat() {
    let (world, clock) = World::at_send_time();
    jobs_made_in(
        "imessage:ari#side",
        &["dinner"],
        &world,
        &clock,
        Arc::default(),
    );
    assert_eq!(world.outbox.wait_for(1)[0].0, "ari");
}

#[test]
fn a_cancelled_job_asks_nothing_more_and_never_goes_on() {
    let (world, clock, scheduler) = waiting_jobs(&["dinner"]);
    let store = world.daemon.arc_store().unwrap();
    let tools = ouro_daemon::ScheduleTools::new(store.into(), clock.clone());
    let ctx = ToolContext {
        bundle_id: "fixture".into(),
        session_id: "imessage:ari".into(),
        trust: Trust::Family,
        approved: false,
        subagent_depth: 0,
        action_key: None,
    };
    let call = ToolCall {
        id: "cancel-1".into(),
        name: "cancel_scheduled_task".into(),
        input: json!({"id": "dinner"}),
    };
    let done = tools.execute(&call, &ctx);
    assert!(!done.is_error, "{done:?}");
    let before = world.job_said("dinner");
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
    let shown = world.ari_says("approve 101");
    assert!(shown.contains("its job was cancelled"), "{shown}");
    clock.advance(16 * 60 * 1000);
    scheduler.tick();
    assert_eq!(world.job_said("dinner"), before);
}

#[test]
fn a_job_that_ends_its_own_runs_still_finishes_this_one() {
    let (world, _, scheduler) = waiting_jobs(&["last"]);
    let store = world.daemon.arc_store().unwrap();
    let task = store.get_scheduled_task("last").unwrap().unwrap().body;
    assert_eq!(task.status, "cancelled");
    world.ari_says("approve 101");
    scheduler.tick();
    assert!(world.job_said("last").contains("Done with the table."));
}

#[test]
fn a_yes_that_replies_to_the_very_question_approves_it() {
    let (world, clock) = World::at_send_time();
    let ari = json!({
        "id": "friend-ari", "name": "Ari", "trustLevel": "family",
        "externalIds": [
            {"provider": "imessage", "externalId": FAMILY_PHONE},
            {"provider": "telegram", "externalId": "7"},
        ],
    });
    write_file(&world.root, "friends/friend-ari.json", &ari.to_string());
    let host = world.daemon.sense_host().unwrap();
    let (_, token) = ensure_sense_token(&world.root, "telegram").unwrap();
    let plugin = connect(&host, "telegram", &token, Arc::clone(&world.outbox));
    let scheduler = jobs_made_in("telegram:77", &["dinner"], &world, &clock, Arc::default());
    assert_eq!(world.outbox.wait_for(1)[0].0, "77");
    let yes_to = |message: &str| {
        let reply = InboundParams {
            idempotency_key: world.next_key("inbound"),
            transport: "telegram".into(),
            conversation_id: "77".into(),
            thread_id: None,
            sender_external_id: "7".into(),
            sent_at: 1_000,
            content_blocks: vec![ContentBlock::Text { text: "yes".into() }],
            attachments: vec![],
            transport_meta: json!({"reply_to": {"message_id": message}}),
        };
        plugin.send_inbound(&reply).unwrap();
        assert!(host.wait_idle(WAIT));
        scheduler.tick();
        world.waiting()
    };
    assert_eq!(yes_to("another"), 1);
    assert_eq!(yes_to("imsg-1"), 0);
}

#[test]
fn a_job_made_in_a_thread_of_its_own_is_left_to_approvals() {
    let (world, clock) = World::at_send_time();
    let scheduler = jobs_made_in("telegram:77#5", &["dinner"], &world, &clock, Arc::default());
    clock.advance(16 * 60 * 1000);
    scheduler.tick();
    assert_eq!(world.waiting(), 1);
    assert!(!world.job_said("dinner").contains("in time"));
}

#[test]
fn a_job_whose_model_fails_after_the_yes_still_goes_on() {
    let (world, clock) = World::at_send_time();
    let fails = Arc::new(AtomicUsize::new(5));
    let scheduler = jobs_made_in("imessage:ari", &["dinner"], &world, &clock, fails.clone());
    world.ari_says("approve 101");
    for _ in 0..6 {
        assert!(!world.job_said("dinner").contains("Done with the table."));
        scheduler.tick();
        clock.advance(60 * 60 * 1000);
    }
    assert_eq!(fails.load(Ordering::SeqCst), 0);
    let job = world.job_said("dinner");
    assert!(job.contains("Done with the table."), "{job}");
    assert_eq!(
        world.outbox.sent().len(),
        2,
        "the question and the chat's reply"
    );
}

#[test]
fn a_job_that_never_goes_on_says_so_in_its_chat_once() {
    let (world, clock) = World::at_send_time();
    let fails = Arc::new(AtomicUsize::new(usize::MAX));
    let scheduler = jobs_made_in("imessage:ari", &["dinner"], &world, &clock, fails);
    world.ari_says("approve 101");
    for _ in 0..14 {
        scheduler.tick();
        clock.advance(60 * 60 * 1000);
    }
    let stopped = |(_, text): &(String, String)| text.contains("stopped before it was done");
    assert_eq!(world.outbox.sent().iter().filter(|s| stopped(s)).count(), 1);
}

#[test]
fn a_job_whose_last_word_was_never_confirmed_is_let_go() {
    let (world, clock) = World::at_send_time();
    let fails = Arc::new(AtomicUsize::new(usize::MAX));
    let scheduler = jobs_made_in("imessage:ari", &["dinner"], &world, &clock, fails);
    let store = world.daemon.arc_store().unwrap();
    let id = store.list_approvals(None).unwrap()[0].id.clone();
    let key = format!("ask_stopped:{id}");
    let tried = ouro_arc::SideEffectAttempt {
        idempotency_key: &key,
        action: "outbound",
        digest: "an earlier try",
        supports_idempotency: false,
        can_reconcile: false,
    };
    store.begin_side_effect(&tried, 1_000).unwrap();
    world.ari_says("approve 101");
    for _ in 0..14 {
        scheduler.tick();
        clock.advance(60 * 60 * 1000);
    }
    assert!(store.counters_with_prefix("asks_owed:").unwrap().is_empty());
}

#[test]
fn a_job_whose_daemon_stopped_during_the_approved_call_goes_on() {
    let (world, _, scheduler) = waiting_jobs(&["dinner"]);
    world.ari_says("approve 101");
    let store = world.daemon.arc_store().unwrap();
    let id = store.list_approvals(None).unwrap()[0].id.clone();
    // As the daemon that claimed it left it.
    store.incr_counter(&format!("asks_owed:{id}"), 1).unwrap();
    let left = rusqlite::Connection::open(ouro_arc::bundle_db_path(&world.root))
        .unwrap()
        .execute(
            "UPDATE approvals SET body = json_set(body, '$.stage', json(?1))",
            [r#"{"stage":"executing","approved":true}"#],
        );
    assert_eq!(left.unwrap(), 1);
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
    assert!(world.job_said("dinner").contains("Done with the table."));
}

#[test]
fn a_job_nobody_could_be_asked_about_is_told_so() {
    let (world, clock, scheduler) = waiting_jobs(&["dinner"]);
    // As if the daemon had stopped before it asked.
    rusqlite::Connection::open(ouro_arc::bundle_db_path(&world.root))
        .unwrap()
        .execute_batch(
            "DELETE FROM side_effect_payloads WHERE idempotency_key LIKE '%ask:%'; \
             DELETE FROM side_effect_journal WHERE idempotency_key LIKE '%ask:%';",
        )
        .unwrap();
    clock.advance(16 * 60 * 1000);
    scheduler.tick();
    let job = world.job_said("dinner");
    assert!(job.contains("Nobody could be asked in time"), "{job}");
    assert!(job.contains("Done with the table."), "{job}");
}

#[test]
fn an_approval_nobody_answers_tells_its_job() {
    let (world, clock, scheduler) = waiting_jobs(&["dinner"]);
    clock.advance(16 * 60 * 1000);
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
    let job = world.job_said("dinner");
    assert!(job.contains("Nobody answered in time"), "{job}");
    assert!(job.contains("Done with the table."), "it went on: {job}");
    let told = |job: &str| job.matches("Nobody answered in time").count();
    clock.advance(2 * 60 * 1000);
    scheduler.tick();
    assert_eq!(told(&world.job_said("dinner")), 1, "told once");
    assert!(
        world
            .ari_says("approve 101")
            .contains("approved and denied nothing")
    );
}

/// A job Ari's chat handed off, which waits for his yes when the scheduler has looked.
struct HandedOff {
    world: World,
    clock: Arc<ouro_core::ManualClock>,
    scheduler: ouro_daemon::BackgroundScheduler,
    id: String,
}

const CHAT: &str = "imessage:ari";

impl HandedOff {
    fn new(job: &str) -> Self {
        Self::failing(job, Arc::default())
    }

    /// One whose model fails that many times after its call.
    fn failing(job: &str, fails: Arc<AtomicUsize>) -> Self {
        let (world, clock) = World::at_send_time();
        let scheduler = jobs_made_in(CHAT, &[], &world, &clock, fails);
        let id = String::new();
        let mut this = Self {
            world,
            clock,
            scheduler,
            id,
        };
        this.tool(
            "hand_off",
            &json!({"job": job, "done_when": "It is booked."}),
        );
        let store = this.world.daemon.arc_store().unwrap();
        let all = store.list_scheduled_tasks().unwrap();
        this.id = all[0].id.clone();
        this
    }

    /// One whose question reached his chat.
    fn asked() -> Self {
        let this = Self::new("Book the table.");
        this.look(3);
        assert_eq!(this.questions(), 1);
        this
    }

    /// The same, that was told to wait since.
    fn cut_off_then_held() -> Self {
        let this = Self::cut_off();
        this.pause();
        this
    }

    /// One whose approved call was cut off by a restart.
    fn cut_off() -> Self {
        let this = Self::asked();
        this.world.ari_says("approve 101");
        let store = this.world.daemon.arc_store().unwrap();
        let id = store.list_approvals(None).unwrap()[0].id.clone();
        store.incr_counter(&format!("asks_owed:{id}"), 1).unwrap();
        let left = rusqlite::Connection::open(ouro_arc::bundle_db_path(&this.world.root))
            .unwrap()
            .execute(
                "UPDATE approvals SET body = json_set(body, '$.stage', json(?1))",
                [r#"{"stage":"executing","approved":true}"#],
            );
        assert_eq!(left.unwrap(), 1);
        this
    }

    /// One told to wait after the turn that needs a yes ended, and before anyone was asked.
    fn held_before_it_asks() -> Self {
        let this = Self::new("Book the table.");
        // With no chat to ask in, nobody is asked yet.
        this.made_by(None);
        this.look(3);
        assert_eq!(this.world.waiting(), 1, "{}", this.job_said());
        this.made_by(Some(CHAT));
        this.pause();
        assert_eq!(this.questions(), 0);
        this
    }

    fn made_by(&self, session: Option<&str>) {
        let store = self.world.daemon.arc_store().unwrap();
        let mut task = store.get_scheduled_task(&self.id).unwrap().unwrap();
        task.body.created_by_session = session.map(Into::into);
        let body = serde_json::to_value(&task.body).unwrap();
        let kind = ouro_arc::KIND_SCHEDULED_TASKS;
        (store.cas_update(kind, &self.id, task.generation, &body)).unwrap();
    }

    /// Calls `tool` from a turn of his chat. Returns the start of what it gave back.
    fn tool(&self, tool: &str, input: &Value) -> String {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let mut req = TurnRequest::new(CHAT, &format!("/tool {tool} {input}"));
        // The same call again is another message, not the same one twice.
        let nth = CALLS.fetch_add(1, Ordering::SeqCst);
        req.inbound_key = Some(format!("tool-{nth}"));
        req.trust = Trust::Family;
        let ran = self
            .world
            .daemon
            .run_turn_arc(&req, Arc::new(SyntheticModel));
        let ran = ran.unwrap();
        assert_eq!(ran.status, "completed", "{}", ran.text);
        ran.text
    }

    /// How often his chat was woken with news of the job that has `text` in it.
    fn told_of(&self, text: &str) -> usize {
        let store = self.world.daemon.arc_store().unwrap();
        let tasks = store.list_scheduled_tasks().unwrap();
        let wakes = tasks.iter().filter(|t| t.id.starts_with("wake-"));
        wakes.filter(|t| t.prompt.contains(text)).count()
    }

    fn runner(&self) -> ouro_daemon::DaemonTurnRunner {
        let daemon = Arc::clone(&self.world.daemon);
        ouro_daemon::DaemonTurnRunner::new(daemon, Arc::new(SyntheticModel), LaneName::Outward)
    }

    fn pause(&self) {
        let all = ouro_sense_host::runner::Hold::All;
        assert!(self.runner().pause_jobs(CHAT, all, None));
        assert!(self.runner().jobs(CHAT).is_empty());
    }

    fn look(&self, times: usize) {
        for _ in 0..times {
            self.clock.advance(1_000);
            self.scheduler.tick();
        }
    }

    /// How often his chat was asked for a yes.
    fn questions(&self) -> usize {
        let sent = self.world.outbox.sent();
        // The chat's model says back what it reads, the question included.
        let asked = |t: &str| t.contains("Run `book`") && !t.contains("synthetic reply");
        sent.iter().filter(|(_, t)| asked(t)).count()
    }

    fn job_said(&self) -> String {
        self.world.job_said(&self.id)
    }

    /// It does nothing for as long as it is on hold, and is done once it is let go on.
    fn stays_until_let_go(&self) {
        let (before, asked) = (self.job_said(), self.questions());
        for minutes in [0, 2, 16, 25 * 60] {
            self.clock.advance(minutes * 60 * 1000);
            self.look(2);
            assert_eq!(
                self.job_said(),
                before,
                "it went on after {minutes} minutes"
            );
            assert_eq!(self.questions(), asked, "asked after {minutes} minutes");
        }
        self.runner().carry_on_jobs(CHAT);
        self.look(3);
    }
}

/// He has the 15 minutes there are to answer, however often and long the job is on hold.
#[test]
fn time_on_hold_is_not_time_to_answer() {
    let job = HandedOff::asked();
    let minutes = |n: u64| {
        job.clock.advance(n * 60 * 1000);
        job.look(1);
    };
    for _ in 0..2 {
        minutes(6);
        job.pause();
        job.stays_until_let_go();
    }
    minutes(2);
    assert_eq!(job.world.waiting(), 1, "{}", job.job_said());
    assert!(!job.job_said().contains("didn't run"), "{}", job.job_said());
    minutes(1);
    job.look(3);
    let said = job.job_said();
    assert!(said.contains("Nobody answered in time"), "{said}");
    assert!(said.contains("Done with the table."), "{said}");
    assert_eq!(job.world.waiting(), 0);
}

/// The turn that lets it go on may have run for long before it does.
#[test]
fn the_time_to_answer_runs_from_when_the_job_is_let_go_on() {
    struct Slow(Arc<ouro_core::ManualClock>);
    impl ModelExecutor for Slow {
        fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
            if r.messages
                .last()
                .is_some_and(|m| m.text().contains("/tool"))
            {
                self.0.advance(10 * 60 * 1000);
            }
            SyntheticModel.complete(r, c)
        }
    }
    let job = HandedOff::asked();
    job.pause();
    let mut req = TurnRequest::new(CHAT, r#"/tool paused_work {"do":"carry_on"}"#);
    req.trust = Trust::Family;
    let slow = Arc::new(Slow(Arc::clone(&job.clock)));
    job.world.daemon.run_turn_arc(&req, slow).unwrap();
    assert_eq!(job.runner().jobs(CHAT).len(), 1, "it is still on hold");
    job.clock.advance(12 * 60 * 1000);
    job.look(2);
    assert_eq!(job.world.waiting(), 1, "{}", job.job_said());
}

#[test]
fn a_yes_to_a_job_on_hold_is_used_once_it_goes_on() {
    let job = HandedOff::asked();
    job.pause();
    job.clock.advance(60 * 60 * 1000);
    job.look(1);
    let told = job.world.ari_says("approve 101");
    assert!(told.contains("The job that asked is on hold"), "{told}");
    assert!(!told.contains("goes on in its own"), "{told}");
    let before = job.job_said();
    job.look(3);
    assert_eq!(job.job_said(), before, "it went on");
    assert_eq!(job.world.waiting(), 1);
    job.runner().carry_on_jobs(CHAT);
    job.look(3);
    let said = job.job_said();
    assert!(said.contains("Done with the table."), "{said}");
    assert!(!said.contains("in time"), "{said}");
}

#[test]
fn a_no_to_a_job_on_hold_is_kept_for_when_it_goes_on() {
    let job = HandedOff::asked();
    job.pause();
    let told = job.world.ari_says("deny 101");
    assert!(told.contains("The job that asked is on hold"), "{told}");
    job.stays_until_let_go();
    let said = job.job_said();
    assert!(said.contains("Done with the table."), "{said}");
    assert!(!said.contains("in time"), "{said}");
    assert_eq!(job.world.waiting(), 0);
}

#[test]
fn a_question_first_asked_after_a_hold_has_all_its_time() {
    let job = HandedOff::held_before_it_asks();
    job.clock.advance(30 * 60 * 1000);
    job.runner().carry_on_jobs(CHAT);
    job.look(1);
    let asked = job.world.outbox.sent();
    let asked = asked.iter().find(|(_, t)| t.contains("Run `book`"));
    let (_, asked) = asked.expect("nobody was asked");
    assert!(asked.contains("within 15 min"), "{asked}");
    job.clock.advance(13 * 60 * 1000);
    job.look(2);
    assert_eq!(job.world.waiting(), 1, "{}", job.job_said());
}

/// What a job is told while it waits for a yes is read, and the yes still runs what it was for.
#[test]
fn a_yes_is_used_whatever_the_job_was_told_since_it_asked() {
    for held in [false, true] {
        let job = match held {
            true => HandedOff::held_before_it_asks(),
            false => HandedOff::asked(),
        };
        let booked = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&booked);
        *job.world.on_call.lock().unwrap() = Some(Box::new(move |call| {
            count.fetch_add(usize::from(call == "book"), Ordering::SeqCst);
        }));
        let words = "By the window, if there is one.";
        job.tool("hand_off", &json!({"id": job.id, "say": words}));
        job.look(2);
        job.clock.advance(10 * 60 * 1000);
        job.runner().carry_on_jobs(CHAT);
        job.look(2);
        job.world.ari_says("approve 101");
        job.look(4);
        let said = job.job_said();
        assert_eq!(booked.load(Ordering::SeqCst), 1, "held: {held}, {said}");
        // What it hears while it works isn't in what a conversation shows.
        let store = job.world.daemon.arc_store().unwrap();
        let kept = store.session_history_blob(&format!("scheduled:{}", job.id));
        assert!(kept.unwrap().unwrap().contains(words), "{said}");
        assert!(said.contains("Done with the table."), "{said}");
        assert!(!said.contains("didn't run"), "{said}");
        assert_eq!(job.world.waiting(), 0);
        assert!(job.runner().jobs(CHAT).is_empty(), "it is still at work");
    }
}

/// A job that asks a second time after it was told something isn't over yet.
#[test]
fn a_job_that_asks_again_is_not_told_of_as_finished() {
    let job = HandedOff::new("Book two tables.");
    job.look(3);
    let words = "By the window, if there is one.";
    job.tool("hand_off", &json!({"id": job.id, "say": words}));
    job.world.ari_says("approve 101");
    job.look(4);
    assert_eq!(job.world.waiting(), 1, "{}", job.job_said());
    assert_eq!(job.questions(), 2);
    assert_eq!(job.told_of("It finished"), 0);
    job.world.ari_says("approve 102");
    job.look(4);
    assert_eq!(job.world.waiting(), 0);
    assert_eq!(job.told_of("It finished"), 1, "{}", job.job_said());
    assert_eq!(job.told_of("its turn failed"), 0);
}

/// Nobody answers in time, so the job finishes without the call, having read what it was told.
#[test]
fn a_job_that_finishes_after_the_time_to_answer_is_told_of_as_finished() {
    let job = HandedOff::asked();
    let words = "By the window, if there is one.";
    job.tool("hand_off", &json!({"id": job.id, "say": words}));
    job.clock.advance(16 * 60 * 1000);
    job.look(4);
    assert_eq!(job.world.waiting(), 0);
    assert_eq!(job.told_of("It finished"), 1, "{}", job.job_said());
    assert_eq!(job.told_of("its turn failed"), 0);
}

/// A turn started in the job's own session answers what it was told, and its question stays open.
#[test]
fn a_turn_beside_an_open_question_does_not_end_the_job() {
    let job = HandedOff::asked();
    let words = "By the window, if there is one.";
    job.tool("hand_off", &json!({"id": job.id, "say": words}));
    let mut req = TurnRequest::new(&format!("scheduled:{}", job.id), "How far are you?");
    req.inbound_key = Some("asked-beside".into());
    req.trust = Trust::Family;
    let ran = job
        .world
        .daemon
        .run_turn_arc(&req, Arc::new(SyntheticModel));
    assert_eq!(ran.unwrap().status, "completed");
    job.look(4);
    assert_eq!(job.world.waiting(), 1);
    assert_eq!(job.told_of("is over"), 0);
    job.world.ari_says("approve 101");
    job.look(4);
    assert_eq!(job.world.waiting(), 0);
    assert_eq!(job.told_of("It finished"), 1, "{}", job.job_said());
    assert_eq!(job.told_of("is over"), 1);
}

/// His chat gets the question itself, so it is woken only for how the job ends.
#[test]
fn a_job_asked_about_in_its_chat_is_told_of_once_when_it_ends() {
    for answer in [Some("approve 101"), Some("deny 101"), None] {
        let job = HandedOff::asked();
        job.look(3);
        assert_eq!(job.told_of("A job you handed off"), 0, "{answer:?}");
        match answer {
            Some(answer) => {
                job.world.ari_says(answer);
            }
            None => job.clock.advance(16 * 60 * 1000),
        }
        job.look(6);
        assert_eq!(job.told_of("It finished"), 1, "{answer:?}");
        assert_eq!(job.told_of("A job you handed off"), 1, "{answer:?}");
        assert_eq!(job.questions(), 1, "{answer:?}");
    }
}

#[test]
fn a_handed_off_job_that_never_goes_on_is_told_of_once() {
    let job = HandedOff::failing("Book the table.", Arc::new(AtomicUsize::new(usize::MAX)));
    job.look(3);
    assert_eq!(job.questions(), 1);
    job.world.ari_says("approve 101");
    for _ in 0..14 {
        job.look(1);
        job.clock.advance(60 * 60 * 1000);
    }
    job.look(2);
    assert_eq!(job.told_of("every try to go on after request 101"), 1);
    assert_eq!(job.told_of("may already have run"), 1);
    assert_eq!(job.told_of("is over"), 1);
    let sent = job.world.outbox.sent();
    let direct = |t: &str| t.starts_with("The job that asked");
    assert!(!sent.iter().any(|(_, t)| direct(t)), "{sent:#?}");
}

/// Whoever tells a job something hears all it waits for before it reads that.
#[test]
fn telling_a_job_something_says_what_it_waits_for() {
    for (answer, on_hold, after) in [
        (
            "approve 101",
            "the call they approved runs",
            "The call they approved runs",
        ),
        (
            "deny 101",
            "reads this only once",
            "It has the answer it asked for",
        ),
    ] {
        let job = HandedOff::asked();
        let says = |parts: &[&str]| {
            let told = job.tool("hand_off", &json!({"id": job.id, "say": "By the window."}));
            for part in parts {
                assert!(told.contains(part), "{answer}: {part} in {told}");
            }
            told
        };
        says(&["It waits for a yes", "doesn't reflect this"]);
        job.pause();
        says(&[
            "It is on hold",
            "has asked them for a yes",
            "doesn't reflect this",
        ]);
        job.world.ari_says(answer);
        let told = says(&["It is on hold", on_hold]);
        assert!(!told.contains("for a yes"), "{told}");
        job.runner().carry_on_jobs(CHAT);
        says(&[after]);
    }
}

/// Nobody can deny a request that never reached them.
#[test]
fn a_held_job_whose_question_was_not_sent_is_not_said_to_have_asked() {
    let job = HandedOff::held_before_it_asks();
    let told = job.tool("hand_off", &json!({"id": job.id, "say": "By the window."}));
    assert!(told.contains("It is on hold"), "{told}");
    assert!(told.contains("it asks them for a yes"), "{told}");
    assert!(told.contains("doesn't reflect this"), "{told}");
    assert!(told.contains("or the time"), "{told}");
    assert!(!told.contains("deny"), "{told}");
}

/// Lets the jobs go on however the test ends, so that a failed one doesn't hang.
struct LetGo(ouro_daemon::DaemonTurnRunner);

impl Drop for LetGo {
    fn drop(&mut self) {
        self.0.carry_on_jobs(CHAT);
    }
}

/// A yes given through the app waits for the hold too, and a stop still comes before its call.
#[test]
fn a_call_approved_in_the_app_during_a_hold_can_still_be_stopped() {
    let job = HandedOff::asked();
    let booked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&booked);
    *job.world.on_call.lock().unwrap() = Some(Box::new(move |call| {
        count.fetch_add(usize::from(call == "book"), Ordering::SeqCst);
    }));
    job.pause();
    let daemon = &job.world.daemon;
    let store = daemon.arc_store().unwrap();
    let asked = store.list_approvals(None).unwrap().remove(0);
    let yes = ouro_core::policy::ApprovalAnswer {
        checkpoint_id: asked.id,
        digest: asked.digest,
        approved: true,
        actor_trust: Trust::Family,
    };
    std::thread::scope(|threads| {
        threads.spawn(|| {
            let booker = Arc::new(Booker(Arc::default()));
            let _ = daemon.decide_approval_arc(&yes, None, LaneName::Inner, booker);
        });
        let _ends = LetGo(job.runner());
        let until = Instant::now() + WAIT;
        while store.list_approvals(None).unwrap()[0].stage.is_pending() {
            assert!(Instant::now() < until, "the yes was never taken");
            std::thread::sleep(Duration::from_millis(5));
        }
        let told = job.tool("hand_off", &json!({"id": job.id, "say": "By the window."}));
        assert!(told.contains("It is on hold"), "{told}");
        assert!(told.contains("stop the job"), "{told}");
        job.tool("paused_work", &json!({"do": "stop"}));
    });
    assert_eq!(booked.load(Ordering::SeqCst), 0, "{}", job.job_said());
}

/// A call that is under way finishes, whatever the job was told.
#[test]
fn a_job_held_during_its_approved_call_is_not_said_to_start_it_later() {
    let job = HandedOff::asked();
    job.world.ari_says("approve 101");
    let (began, begins) = std::sync::mpsc::channel();
    let (end, ends) = std::sync::mpsc::channel::<()>();
    let ends = Mutex::new(ends);
    *job.world.on_call.lock().unwrap() = Some(Box::new(move |call| {
        if call == "book" {
            began.send(()).unwrap();
            let _ = ends.lock().unwrap().recv_timeout(WAIT);
        }
    }));
    let scheduler = &job.scheduler;
    job.clock.advance(1_000);
    let told = std::thread::scope(|threads| {
        threads.spawn(|| scheduler.tick());
        let _ends = LetGo(job.runner());
        begins.recv_timeout(WAIT).expect("the call never began");
        job.pause();
        let told = job.tool("hand_off", &json!({"id": job.id, "say": "By the window."}));
        let stopped = job.tool("paused_work", &json!({"do": "stop"}));
        end.send(()).unwrap();
        assert!(stopped.contains("still go through"), "{stopped}");
        told
    });
    assert!(told.contains("It is on hold"), "{told}");
    assert!(told.contains("may be running already"), "{told}");
}

/// Another job's question that can't be read keeps no job from what it was told.
#[test]
fn a_question_that_cannot_be_read_holds_up_no_other_job() {
    let job = HandedOff::asked();
    job.world.ari_says("approve 101");
    job.look(3);
    let store = job.world.daemon.arc_store().unwrap();
    store.incr_counter("asks_owed:another", 1).unwrap();
    let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(&job.world.root)).unwrap();
    let sql = "INSERT INTO side_effect_payloads (idempotency_key, payload) VALUES (?1, '{}')";
    assert_eq!(db.execute(sql, ["decisions:ask:another"]).unwrap(), 1);
    let words = "Tell them it is a birthday.";
    let told = job.tool("hand_off", &json!({"id": job.id, "say": words}));
    assert!(told.contains("It had ended"), "{told}");
    job.look(3);
    assert!(job.job_said().contains(words), "{}", job.job_said());
}

/// A hold brings no question back whose time was up before it.
#[test]
fn a_question_that_ran_out_before_the_hold_takes_no_answer() {
    let job = HandedOff::asked();
    job.clock.advance(16 * 60 * 1000);
    job.pause();
    job.look(1);
    let told = job.world.ari_says("approve 101");
    assert!(told.contains("This approved and denied nothing"), "{told}");
    job.stays_until_let_go();
    let said = job.job_said();
    assert!(said.contains("Nobody answered in time"), "{said}");
}

/// Whoever lists the approvals sees that its time stands still, and how much is left.
#[test]
fn the_approvals_say_which_is_on_hold() {
    let job = HandedOff::asked();
    let listed = || {
        let all = job.world.daemon.approvals_snapshot().unwrap();
        let left = all["approvals"][0]["expires_at_ms"].as_u64().unwrap()
            - ouro_core::Clock::now_ms(job.clock.as_ref());
        (all["approvals"][0]["on_hold"].clone(), left)
    };
    let (on_hold, before) = listed();
    assert_eq!(on_hold, false);
    job.pause();
    job.clock.advance(60 * 60 * 1000);
    assert_eq!(listed(), (json!(true), before));
    let card = || {
        let view = job.world.daemon.composed_ui_view("approvals", None);
        view.unwrap().to_string()
    };
    assert!(card().contains("On hold."), "{}", card());
    job.runner().carry_on_jobs(CHAT);
    assert_eq!(listed(), (json!(false), before));
    assert!(!card().contains("On hold."), "{}", card());
}

/// While the store can't say what a job waits for, it counts as waiting for something.
#[test]
fn a_question_that_cannot_be_read_neither_ends_nor_misses_a_hold() {
    let job = HandedOff::cut_off();
    let store = job.world.daemon.arc_store().unwrap();
    let id = store.list_approvals(None).unwrap()[0].id.clone();
    let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(&job.world.root)).unwrap();
    let key = format!("decisions:ask:{id}");
    let ask = store.side_effect_payload(&key).unwrap().unwrap();
    let write = |body: &str| {
        let sql = "UPDATE side_effect_payloads SET payload = ?1 WHERE idempotency_key = ?2";
        assert_eq!(db.execute(sql, [body, &key]).unwrap(), 1);
    };
    write("{}");
    job.pause();
    let session = format!("scheduled:{}", job.id);
    job.look(3);
    assert!(job.runner().is_on_hold(&session));
    write(&ask.to_string());
    job.stays_until_let_go();
    let said = job.job_said();
    assert!(said.contains("Done with the table."), "{said}");
}

/// A job may end its own runs and still wait for a yes.
#[test]
fn a_job_that_cancelled_itself_is_held_while_it_asks() {
    let job = HandedOff::asked();
    let store = job.world.daemon.arc_store().unwrap();
    store.cancel_scheduled_task(&job.id).unwrap();
    job.pause();
    job.stays_until_let_go();
    job.world.ari_says("approve 101");
    job.look(3);
    let said = job.job_said();
    assert!(said.contains("Done with the table."), "{said}");
    // It ended only its own runs, so nobody tells it to stop.
    assert!(!said.contains("was cancelled"), "{said}");
}

/// They said to wait before its question went out.
#[test]
fn a_job_told_to_wait_just_before_it_asks_asks_once_it_goes_on() {
    let job = HandedOff::held_before_it_asks();
    job.look(3);
    assert_eq!(job.questions(), 0);
    assert!(job.runner().jobs(CHAT).is_empty(), "it isn't on hold");
    job.runner().carry_on_jobs(CHAT);
    job.look(3);
    assert_eq!(job.questions(), 1);
    job.world.ari_says("approve 101");
    job.look(3);
    let said = job.job_said();
    assert!(said.contains("Done with the table."), "{said}");
}

/// Says that it was asked, and answers nothing until its turn is cancelled.
struct Waits(Mutex<std::sync::mpsc::Sender<()>>);

impl ModelExecutor for Waits {
    fn complete(&self, _: &ModelRequest, cancel: &CancelToken) -> Result<ModelStream, ModelError> {
        self.0.lock().unwrap().send(()).unwrap();
        let until = Instant::now() + WAIT;
        while !cancel.is_cancelled() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        Err(ModelError::Cancelled)
    }
}

#[test]
fn a_job_stopped_in_the_turn_a_yes_began_never_goes_on() {
    let job = HandedOff::asked();
    job.world.ari_says("approve 101");
    let (came, comes) = std::sync::mpsc::channel();
    let goes_on = ouro_daemon::BackgroundScheduler::new(
        Arc::clone(&job.world.daemon),
        Arc::new(Waits(Mutex::new(came))),
        ouro_daemon::SchedulerConfig::default(),
    );
    std::thread::scope(|threads| {
        threads.spawn(|| goes_on.tick());
        comes.recv_timeout(WAIT).expect("it never went on");
        job.pause();
        job.tool("paused_work", &json!({"do": "stop"}));
    });
    let before = job.job_said();
    for _ in 0..3 {
        job.clock.advance(2 * 60 * 1000);
        job.look(2);
    }
    assert_eq!(job.job_said(), before);
    assert_eq!(job.world.waiting(), 0);
}

#[test]
fn a_job_held_after_a_yes_is_still_on_hold_after_a_restart() {
    let job = HandedOff::cut_off_then_held();
    job.stays_until_let_go();
    let said = job.job_said();
    assert!(said.contains("Done with the table."), "{said}");
    assert_eq!(job.world.waiting(), 0);
}

#[test]
fn a_job_stopped_while_a_yes_is_owed_never_goes_on() {
    let job = HandedOff::cut_off_then_held();
    let before = job.job_said();
    job.tool("paused_work", &json!({"do": "stop"}));
    for _ in 0..3 {
        job.clock.advance(2 * 60 * 1000);
        job.look(2);
    }
    assert_eq!(job.job_said(), before);
    assert_eq!(job.world.waiting(), 0);
    assert!(job.runner().jobs(CHAT).is_empty());
}

/// A stop waits for the turn a job goes on in after a yes, and not when that is on hold.
#[test]
fn a_stop_waits_for_a_job_that_goes_on_unless_it_is_on_hold() {
    for held in [false, true] {
        let job = HandedOff::asked();
        job.world.ari_says("approve 101");
        let (came, comes) = std::sync::mpsc::channel();
        let runner = job.runner();
        *job.world.on_call.lock().unwrap() = Some(Box::new(move |_| {
            if held {
                runner.pause_jobs(CHAT, ouro_sense_host::runner::Hold::All, None);
            }
            came.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(500));
        }));
        let running = ouro_daemon::BackgroundScheduler::new(
            Arc::clone(&job.world.daemon),
            Arc::new(Booker(Arc::default())),
            ouro_daemon::SchedulerConfig {
                tick_interval: Duration::from_millis(10),
                ..Default::default()
            },
        )
        .spawn();
        comes.recv_timeout(WAIT).expect("it never went on");
        let (tell, told) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            running.stop();
            tell.send(()).unwrap();
        });
        told.recv_timeout(WAIT).expect("the stop waited for it");
        let done = || job.job_said().contains("Done with the table.");
        assert_eq!(done(), !held, "{}", job.job_said());
        // Its turn is still there in this process, and ends with it.
        job.runner().carry_on_jobs(CHAT);
        let until = Instant::now() + WAIT;
        while !done() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(done(), "{}", job.job_said());
    }
}
