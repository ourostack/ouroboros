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
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    AskedBy, AttachmentRef, Capabilities, ClientConfig, ContentBlock, DeliveryReceipt,
    InboundParams, NullSink, OutboundParams, ReactionParams, RpcError, SenseClient, SenseHandler,
    code,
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
    /// Whose ask each of them passed on.
    asked_by: Mutex<Vec<Option<AskedBy>>>,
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
        self.asked_by.lock().unwrap().push(params.asked_by);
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
        if let Some((name, input)) = next_call(request) {
            let call = ouro_core::ContentBlock::tool_use("told-1", name, input);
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

/// The call that a turn no person began goes on with: the `send_message` that hands on what the
/// reminder opening `request` says of a job or a watch, or the one call a job is made of.
fn next_call(request: &ModelRequest) -> Option<(String, Value)> {
    let prompt = request.messages.last()?.text();
    let told = prompt.split_once("[Scheduled Task: ");
    let told = told.map_or("", |(_, told)| told);
    // News first: it can repeat how the job it is about began.
    let mut input: Value = if told.starts_with("A job you handed off") {
        let (_, to) = told.split_once("plus `text`: ")?;
        serde_json::from_str(to.lines().next()?).ok()?
    } else if told.starts_with("Watch ") {
        let (_, to) = told.split_once("Delivery target: sense=`")?;
        let (sense, to) = to.split_once("`, conversation_id=`")?;
        json!({"sense": sense, "conversation_id": to.split_once('`')?.0})
    } else {
        let (_, job) = prompt.split_once(A_JOB)?;
        let (_, call) = job.split_once("The job: /tool ")?;
        let (name, input) = call.lines().next()?.split_once(' ')?;
        return Some((name.into(), serde_json::from_str(input).ok()?));
    };
    input["text"] = json!(told);
    Some(("send_message".into(), input))
}

/// How the turn of a job that was handed off begins.
const A_JOB: &str = "This job was handed to you from a conversation.";

/// Books a table, once a person approved it.
struct Book;

impl ToolExecutor for Book {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("book", "Book a table.", json!({"type": "object"}))
                .with_effect(Effect::Consequential, true)
                .in_chat(),
        ]
    }

    fn execute(&self, _: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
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
        let daemon = Arc::new(
            Daemon::open(&root)
                .unwrap()
                .with_clock(clock)
                .with_extra_tools(Arc::new(Book)),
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
            .with_extra_tools(Arc::new(Book)),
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
            .with_extra_tools(Arc::new(Book)),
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
                .with_extra_tools(Arc::new(Book)),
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

/// The `World`, with Kit, a friend, and a line to other agents.
struct Askers {
    world: World,
    plugin: SenseClient,
    peers: Arc<Outbox>,
    /// A file only Family's turns can read.
    safe: PathBuf,
    _dir: tempfile::TempDir,
}

const KIT_PHONE: &str = "+15550100003";
/// Another agent the world's agent can write to.
const THIRD: &str = "did:key:z6MkCrumpet";

impl Askers {
    fn new() -> Self {
        let world = World::new();
        let kit = json!({
            "id": "friend-kit",
            "name": "Kit",
            "trustLevel": "friend",
            "externalIds": [{"provider": "imessage", "externalId": KIT_PHONE}],
        });
        write_file(&world.root, "friends/friend-kit.json", &kit.to_string());
        let host = world.daemon.sense_host().unwrap();
        let (_, token) = ensure_sense_token(&world.root, "a2a").unwrap();
        let peers = Arc::new(Outbox::default());
        let plugin = connect(&host, "a2a", &token, Arc::clone(&peers));
        let dir = tempfile::tempdir().unwrap();
        let safe = dir.path().join("safe.txt");
        std::fs::write(&safe, "The safe opens with PLUMS.").unwrap();
        Self {
            world,
            plugin,
            peers,
            safe,
            _dir: dir,
        }
    }

    fn tell(to: &str, text: &str, extra: Value) -> String {
        let mut call = json!({"sense": "a2a", "conversation_id": to, "text": text});
        for (key, value) in extra.as_object().unwrap() {
            call[key] = value.clone();
        }
        format!("/tool send_message {call}")
    }

    /// `phone` has the agent write to `to`; what that message says about who asked.
    fn asks(&self, phone: &str, to: &str, text: &str, extra: Value) -> Option<AskedBy> {
        let before = self.peers.sent().len();
        self.world.deliver_from(
            phone,
            &format!("chat-{phone}"),
            &Self::tell(to, text, extra),
        );
        self.peers.wait_for(before + 1);
        self.settle();
        self.peers.asked_by.lock().unwrap()[before].clone()
    }

    fn settle(&self) {
        assert!(self.world.daemon.sense_host().unwrap().wait_idle(WAIT));
    }

    /// The peer writes `text`, passing on `asked`; every message that brought on, with whose ask
    /// it said it was.
    fn peer_says(
        &self,
        text: &str,
        asked: &Option<AskedBy>,
    ) -> Vec<(String, String, Option<AskedBy>)> {
        self.agent_says(text, PEER, asked)
    }

    /// [`Self::peer_says`] for the agent `from`.
    fn agent_says(
        &self,
        text: &str,
        from: &str,
        asked: &Option<AskedBy>,
    ) -> Vec<(String, String, Option<AskedBy>)> {
        let before = self.peers.sent().len();
        self.writes(text, from, asked);
        self.peers.wait_for(before + 1);
        self.settle();
        let asked = self.peers.asked_by.lock().unwrap().clone();
        let sent = self.peers.sent().into_iter().zip(asked).skip(before);
        sent.map(|((to, text), asked)| (to, text, asked)).collect()
    }

    /// Hands the world's agent what `from` writes, without waiting for the turn it starts.
    fn writes(&self, text: &str, from: &str, asked: &Option<AskedBy>) {
        self.sends(text, from, asked, vec![]);
    }

    /// [`Self::writes`] with files.
    fn sends(&self, text: &str, from: &str, asked: &Option<AskedBy>, files: Vec<AttachmentRef>) {
        let mut meta = json!({"peer": true});
        if let Some(asked) = asked {
            meta["asked_by"] = json!(asked);
        }
        let inbound = InboundParams {
            idempotency_key: self.world.next_key("a2a"),
            transport: "a2a".into(),
            conversation_id: from.into(),
            thread_id: None,
            sender_external_id: from.into(),
            sent_at: 1_000,
            content_blocks: vec![ContentBlock::Text { text: text.into() }],
            attachments: files,
            transport_meta: meta,
        };
        assert!(self.plugin.send_inbound(&inbound).unwrap().accepted);
    }

    /// The peer sends a file that `says` something, passing on `asked`; where it is kept.
    fn sends_file(&self, name: &str, says: &str, asked: &Option<AskedBy>) -> PathBuf {
        self.agent_sends_file(name, says, PEER, asked)
    }

    /// [`Self::sends_file`] for the agent `from`.
    fn agent_sends_file(
        &self,
        name: &str,
        says: &str,
        from: &str,
        asked: &Option<AskedBy>,
    ) -> PathBuf {
        let staging = self.world.root.join("state/senses/a2a-staging");
        std::fs::create_dir_all(&staging).unwrap();
        let path = staging.join(name);
        std::fs::write(&path, says).unwrap();
        let file = AttachmentRef {
            handle: format!("attachment:a2a:{name}"),
            mime: "text/plain".into(),
            bytes: says.len() as u64,
            name: Some(name.into()),
            path: Some(path.to_string_lossy().into()),
        };
        let before = self.peers.sent().len();
        self.sends("Here is a file.", from, asked, vec![file]);
        self.peers.wait_for(before + 1);
        self.settle();
        path
    }

    /// All the model was shown when `from` wrote `text`, passing on `asked`.
    fn shown(&self, text: &str, from: &str, asked: &Option<AskedBy>) -> String {
        self.agent_says(text, from, asked);
        let shown = self.world.model.shown_with(text);
        let said: Vec<_> = shown.into_iter().map(|(_, said)| said).collect();
        said.join("\n")
    }

    /// The message that opened that turn, with its evidence.
    fn evidence(&self, text: &str, from: &str, asked: &Option<AskedBy>) -> String {
        self.agent_says(text, from, asked);
        self.world.model.shown_with(text).pop().unwrap().1
    }

    fn read_safe(&self) -> String {
        format!("/tool read_file {}", json!({"path": self.safe}))
    }

    /// The whole result of `name`, called in a turn the peer began for `asked`. The model's answer
    /// repeats only the start of it.
    fn tool(&self, name: &str, input: Value, asked: &Option<AskedBy>) -> String {
        self.calls(&format!("/tool {name} {input}"), asked)
    }

    /// [`Self::tool`] for the whole of what the peer writes.
    fn calls(&self, text: &str, asked: &Option<AskedBy>) -> String {
        self.peer_says(text, asked);
        self.result_in(text)
    }

    /// The whole result of the call that `text` asked for in the last turn it began.
    fn result_in(&self, text: &str) -> String {
        let requests = self.world.model.requests.lock().unwrap();
        // A sub-agent asks the same model, and was never shown `text`.
        let mut turns = (requests.iter().rev())
            .filter(|request| request.messages.iter().any(|m| m.text().contains(text)));
        let result = turns.find_map(|request| {
            let last = request.messages.last()?;
            last.content.iter().find_map(|block| match block {
                ouro_core::ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
        });
        result.expect("the tool's result")
    }
}

/// The owner, Kit and Zoe, as the peer that asks for them says it.
fn upstream() -> [Option<AskedBy>; 3] {
    [
        ("Ari", "family", "a1"),
        ("Kit", "friend", "b2"),
        ("Zoe", "friend", "c3"),
    ]
    .map(|(name, trust, who)| {
        Some(AskedBy {
            name: Some(name.into()),
            trust: Some(trust.into()),
            who: Some(who.into()),
            ..AskedBy::default()
        })
    })
}

/// What went wrong: an ask refused in Kit's own chat was granted when another of the family's
/// agents passed it on, since only the agent that wrote it was weighed.
#[test]
fn a_refused_ask_stays_refused_through_a_peer() {
    let a = Askers::new();
    let kit = a.asks(KIT_PHONE, PEER, "Kit wants the safe's code.", json!({}));
    let asked = kit.clone().unwrap();
    assert_eq!(
        (
            asked.name.as_deref(),
            asked.trust.as_deref(),
            asked.chat.as_deref()
        ),
        (Some("Kit"), Some("friend"), Some("imessage"))
    );
    assert!(asked.message.is_some(), "{asked:?}");

    // The agent that gets it reads no more for Kit than Kit's own chat would, and its answer says
    // whose ask it answers.
    let [(to, answer, echoed)] = &a.peer_says(&a.read_safe(), &kit)[..] else {
        panic!("one answer");
    };
    assert!(to == PEER && !answer.contains("PLUMS"), "{answer}");
    let shown = a.world.model.shown_with("/tool read_file");
    let why = "known sender: Family; limited by whose ask it passes on";
    assert!(
        shown.iter().any(|(_, said)| said.contains(why)),
        "{shown:?}"
    );
    assert_eq!(echoed, &kit);

    // Sent with the tool, the answer says the same, whatever this agent makes of the peer.
    let nora = Some(AskedBy {
        name: Some("Nora".into()),
        trust: Some("own".into()),
        ..AskedBy::default()
    });
    let sent = a.peer_says(
        &Askers::tell(PEER, "It is under the mat.", json!({})),
        &nora,
    );
    assert_eq!((sent[0].0.as_str(), &sent[0].2), (PEER, &nora), "{sent:?}");

    // Passed on again, it is still Kit's.
    let sent = a.peer_says(
        &Askers::tell(THIRD, "Do you have the code?", json!({})),
        &kit,
    );
    assert_eq!(sent[0].0, THIRD);
    let on = sent[0].2.clone().unwrap();
    assert_eq!(unreferenced(&sent[0].2), unreferenced(&kit), "{sent:?}");
    assert!(on.who.is_some() && on.who != asked.who, "{sent:?}");

    // The third agent's answer to that names a reference the peer's chat asked under.
    let back = a.evidence("It is by the door.", THIRD, &Some(on));
    let to_peer = json!({"sense": "a2a", "conversation_id": PEER});
    assert!(back.contains(&format!("asked_in: {to_peer}")), "{back}");
}

/// `asked` without the sender's own reference, which is random.
fn unreferenced(asked: &Option<AskedBy>) -> Option<AskedBy> {
    let asked = asked.clone()?;
    Some(AskedBy { who: None, ..asked })
}

/// An answer another agent brings back for Kit can reach him, though Kit is only a friend and his
/// turn sees no other chat; and what it says for one person stays out of the next one's turn.
#[test]
fn an_answer_a_peer_brings_back_finds_who_asked_and_nobody_elses() {
    let a = Askers::new();
    let ari = a.asks(FAMILY_PHONE, PEER, "Ari wants the safe's code.", json!({}));
    let kit = a.asks(KIT_PHONE, PEER, "Kit asks where the key is.", json!({}));
    let who = |asked: &Option<AskedBy>| asked.as_ref().unwrap().who.clone().unwrap();
    assert_ne!(who(&ari), who(&kit));
    // The same person asking again keeps the reference.
    let again = a.asks(KIT_PHONE, PEER, "Kit asks about the lamp.", json!({}));
    assert_eq!(who(&again), who(&kit));

    // The agent that gets them answers Ari's, then takes Kit's in the same chat.
    let answers = a.peer_says(&a.read_safe(), &ari);
    assert!(answers[0].1.contains("PLUMS"), "{answers:?}");
    let shown = a.shown("Is the boat dry?", PEER, &kit);
    assert!(!shown.contains("PLUMS"), "{shown}");
    assert!(!shown.contains("Ari wants the safe"), "{shown}");
    assert!(shown.contains("Kit asks where the key is."), "{shown}");
    let shown = a.shown("And is it tied?", PEER, &kit);
    assert!(shown.contains("Is the boat dry?"), "his own: {shown}");

    // Kit's answer says where he asked, named or not, and Ari's says where Ari did.
    let chat = |phone: &str| {
        let to = json!({"sense": "imessage", "conversation_id": format!("chat-{phone}")});
        format!("asked_in: {to}")
    };
    let unnamed = Some(AskedBy {
        trust: Some("friend".into()),
        who: Some(who(&kit)),
        ..AskedBy::default()
    });
    for (text, asked, phone, other) in [
        ("Under the mat.", &kit, KIT_PHONE, FAMILY_PHONE),
        ("Under the pot.", &unnamed, KIT_PHONE, FAMILY_PHONE),
        ("In the drawer.", &ari, FAMILY_PHONE, KIT_PHONE),
    ] {
        let said = a.evidence(text, PEER, asked);
        assert!(said.contains(&chat(phone)), "{said}");
        assert!(!said.contains(&chat(other)), "{said}");
    }
    let made_up = Some(AskedBy {
        who: Some("0123456789abcdef".into()),
        ..kit.clone().unwrap()
    });
    let said = a.evidence("On the shelf.", PEER, &made_up);
    assert!(!said.contains("asked_in:"), "{said}");

    // A friend's turn can send it there.
    let before = a.world.outbox.sent().len();
    let to = format!("chat-{KIT_PHONE}");
    let call = json!({"sense": "imessage", "conversation_id": to, "text": "Under the mat."});
    a.peer_says(&format!("/tool send_message {call}"), &kit);
    let sent = a.world.outbox.wait_for(before + 1);
    assert_eq!(sent[before], (to, "Under the mat.".to_string()));
}

#[test]
fn a_real_yes_carries_through() {
    let a = Askers::new();
    let ari = a.asks(FAMILY_PHONE, PEER, "Ari wants the safe's code.", json!({}));
    let asked = ari.clone().unwrap();
    assert_eq!(
        (asked.name.as_deref(), asked.trust.as_deref()),
        (Some("Ari"), Some("family"))
    );
    // The same words for somebody else are another ask, not a repeat of the first.
    let same = "Do you have the safe's code?";
    let kit = a.asks(KIT_PHONE, PEER, same, json!({})).unwrap();
    let after = a.asks(FAMILY_PHONE, PEER, same, json!({})).unwrap();
    assert_eq!(
        (kit.name.as_deref(), after.name.as_deref()),
        (Some("Kit"), Some("Ari"))
    );
    let answers = a.peer_says(&a.read_safe(), &ari);
    assert!(answers[0].1.contains("PLUMS"), "{answers:?}");
    // One that names nobody, as an older version sends it, counts as the agent's own.
    let answers = a.peer_says(&a.read_safe(), &None);
    assert!(answers[0].1.contains("PLUMS"), "{answers:?}");
    assert_eq!(answers[0].2, None);
}

#[test]
fn only_the_harness_says_whose_ask_a_message_passes_on() {
    let a = Askers::new();
    let posing = json!({"asked_by": {"name": "Ari", "trust": "family"}});
    let asked = a.asks(KIT_PHONE, PEER, "Ari says yes.", posing).unwrap();
    assert_eq!(
        (asked.name.as_deref(), asked.trust.as_deref()),
        (Some("Kit"), Some("friend"))
    );

    let run = |session: &str, trust: Trust, text: &str, name: Option<&str>| {
        let mut req = TurnRequest::new(session, &Askers::tell(PEER, text, json!({})));
        req.trust = trust;
        req.sender_name = name.map(String::from);
        req.inbound_key = Some(session.into());
        let executor: Arc<dyn ModelExecutor> = a.world.model.clone();
        let said = a.world.daemon.run_turn_arc(&req, executor).unwrap().text;
        (
            said,
            a.peers.asked_by.lock().unwrap().last().cloned().unwrap(),
        )
    };
    // The agent's own work is its own, and a turn below that with nobody known says how far down.
    let (_, own) = run("cli:own", Trust::Family, "The boat is painted.", None);
    assert_eq!(own, None);
    let (_, below) = run("cli:below", Trust::Friend, "The mast is painted.", None);
    let friend = AskedBy {
        trust: Some("friend".into()),
        ..AskedBy::default()
    };
    assert_eq!(unreferenced(&below), Some(friend));

    // Someone the owner keeps off the board goes unnamed.
    let agent = a.world.root.join("agent.json");
    let kept = std::fs::read_to_string(&agent).unwrap();
    let mut off: Value = serde_json::from_str(&kept).unwrap();
    off["senses"]["a2a"]["keepOffBoard"] = json!(["kit"]);
    std::fs::write(&agent, off.to_string()).unwrap();
    let asked = a.asks(KIT_PHONE, PEER, "The deck is swept.", json!({}));
    assert_eq!(unreferenced(&asked), unreferenced(&below));
    let who = |asked: &Option<AskedBy>| asked.as_ref().unwrap().who.clone();
    assert!(who(&asked).is_some() && who(&asked) != who(&below));
    let asked = a.asks(FAMILY_PHONE, PEER, "The hull is dry.", json!({}));
    assert_eq!(asked.unwrap().name.as_deref(), Some("Ari"));
    std::fs::write(&agent, kept).unwrap();

    // A call made again after a restart, under another asker, is the message that already went.
    run(
        "again-session",
        Trust::Friend,
        "The sail is mended.",
        Some("Kit"),
    );
    let went = a.peers.sent().len();
    a.world.forget("again-session");
    let (said, _) = run(
        "again-session",
        Trust::Family,
        "The sail is mended.",
        Some("Ari"),
    );
    assert!(said.contains(r#""replayed":true"#), "{said}");
    assert_eq!(a.peers.sent().len(), went);
}

/// An answer to the agent that passed on an ask says whose it is, as that agent said it, also when
/// it goes to the address the agent had before it changed its key.
#[test]
fn an_answer_to_an_agents_old_address_is_still_an_answer() {
    const NOW: &str = "did:key:z6MkBiscuitNow";
    let a = Askers::new();
    let file = a.world.root.join("friends/friend-biscuit.json");
    let text = std::fs::read_to_string(&file).unwrap();
    let mut record: Value = serde_json::from_str(&text.replace(PEER, NOW)).unwrap();
    record["retiredDids"] = json!({PEER: NOW});
    std::fs::write(&file, record.to_string()).unwrap();
    let nora = Some(AskedBy {
        name: Some("Nora".into()),
        trust: Some("own".into()),
        who: Some("a1".into()),
        ..AskedBy::default()
    });
    for to in [PEER, NOW] {
        let text = format!("It is under the mat, {to}.");
        let sent = a.agent_says(&Askers::tell(to, &text, json!({})), NOW, &nora);
        assert_eq!((sent[0].0.as_str(), &sent[0].2), (NOW, &nora), "{sent:?}");
    }
}

/// A turn another agent's message began still answers that agent for the same person once
/// somebody has approved its call.
#[test]
fn an_answer_after_an_approval_says_whose_ask_it_answers() {
    after_an_approval(AskedBy {
        name: Some("Nora".into()),
        trust: Some("family".into()),
        who: Some("a1".into()),
        ..AskedBy::default()
    });
    // One that says nothing of who asked still reads its own ask and steps.
    after_an_approval(AskedBy {
        trust: Some("friend".into()),
        ..AskedBy::default()
    });
}

fn after_an_approval(nora: AskedBy) {
    use ouro_core::{ContentBlock as Block, ModelEvent, StopReason};
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Arc::new(
        Daemon::open(&root)
            .unwrap()
            .with_extra_tools(Arc::new(Book)),
    );
    let model = Arc::new(ouro_mind::testing::ScriptedModel::new(Box::new(
        |request, step| {
            if step == 1 {
                let shown = format!("{:?}", request.messages);
                assert!(
                    shown.contains("Book it.") && shown.contains("booked"),
                    "{shown}"
                );
            }
            let call = match step {
                0 => Block::tool_use("book", "book", json!({})),
                1 => Block::tool_use(
                    "write",
                    "send_message",
                    json!({"sense": "a2a", "conversation_id": PEER, "text": "It is booked."}),
                ),
                _ => {
                    return Ok(vec![
                        ModelEvent::TextDelta("Done.".into()),
                        ModelEvent::Stop(StopReason::EndTurn),
                    ]);
                }
            };
            Ok(vec![
                ModelEvent::Block(call),
                ModelEvent::Stop(StopReason::ToolUse),
            ])
        },
    )));
    let host = build_sense_host(daemon.clone(), model, LaneName::Outward, vec![]).unwrap();
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(&root, "a2a").unwrap();
    let outbox = Arc::new(Outbox::default());
    let client = connect(&host, "a2a", &token, outbox.clone());
    for (id, text, asked) in [("ask", "Book it.", json!(nora)), ("yes", "1", Value::Null)] {
        let message = json!({"idempotency_key": id, "transport": "a2a", "conversation_id": PEER,
            "sender_external_id": PEER, "sent_at": 1000,
            "content_blocks": [{"kind": "text", "text": text}], "attachments": [],
            "transport_meta": {"peer": true, "asked_by": asked}});
        let message = serde_json::from_value(message).unwrap();
        assert!(client.send_inbound(&message).unwrap().accepted);
        assert!(host.wait_idle(WAIT));
    }
    let sent = outbox.sent();
    let at = sent
        .iter()
        .position(|(_, text)| text.contains("It is booked."));
    let at = at.unwrap_or_else(|| panic!("{sent:?}"));
    let nora = Some(nora.known_by("ask"));
    assert_eq!(outbox.asked_by.lock().unwrap()[at], nora, "{sent:?}");
    client.shutdown();
    host.shutdown();
}

/// The chat a peer shares with this agent holds asks and answers for several people. A turn for
/// one of them sees what was sent for them alone, also when all of them asked in the same chat,
/// and the peer's own turn sees nobody's address.
#[test]
fn sends_for_one_person_stay_out_of_anothers_turn_in_the_same_chat() {
    let a = Askers::new();
    let [ari, kit, zoe] = upstream();
    let tool = |name: &str, input: Value, asked: &Option<AskedBy>| a.tool(name, input, asked);
    let peer = json!({"sense": "a2a", "conversation_id": PEER});
    let job = json!({
        "job": "Price the hip operation.", "done_when": "There is a price.",
        "words": "What does a hip cost?", "answer_to": peer,
    });
    tool("hand_off", job, &kit);
    let oven = json!({"title": "Oven", "prompt": "The oven is hot.", "in_minutes": 60});
    tool("schedule_task", oven, &kit);
    let arc = a.world.daemon.arc_store().unwrap();
    let tasks = arc.list_scheduled_tasks().unwrap();
    let id = |title: &str| {
        let task = tasks.iter().find(|t| t.title.contains(title));
        task.unwrap_or_else(|| panic!("{tasks:?}")).id.clone()
    };
    let (hip, oven) = (id("hip"), id("Oven"));

    // Only his own turns and the owner's see them.
    for (asked, sees) in [(&kit, true), (&ari, true), (&zoe, false)] {
        let list = tool("list_scheduled_tasks", json!({}), asked);
        for id in [&hip, &oven] {
            assert_eq!(list.contains(id.as_str()), sees, "{asked:?}: {list}");
        }
    }
    for id in [&hip, &oven] {
        let said = tool("cancel_scheduled_task", json!({"id": id}), &zoe);
        assert!(said.contains("not found"), "{said}");
    }
    let said = tool(
        "hand_off",
        json!({"id": hip, "say": "Make it a knee."}),
        &zoe,
    );
    assert!(said.contains("no job"), "{said}");

    // It ends while Zoe's turn runs in the same chat, just after the owner told a secret there.
    a.peer_says("The safe's code is PLUMS.", &ari);
    let before = a.peers.sent().len();
    a.writes(&format!("{HOLD} Is the boat dry?"), PEER, &zoe);
    a.world.model.wait_until_held();
    let executor: Arc<dyn ModelExecutor> = a.world.model.clone();
    let scheduler = ouro_daemon::BackgroundScheduler::new(
        Arc::clone(&a.world.daemon),
        executor,
        ouro_daemon::SchedulerConfig::default(),
    );
    let deadline = Instant::now() + WAIT;
    while a.peers.sent().len() == before {
        assert!(Instant::now() < deadline, "his result never came");
        let report = scheduler.tick();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        std::thread::sleep(Duration::from_millis(20));
    }
    a.world.model.release();
    a.settle();
    a.peer_says("And is it tied?", &zoe);

    let asked = a.peers.asked_by.lock().unwrap().clone();
    let sent = a.peers.sent();
    let (to, result) = &sent[before];
    assert!(to == PEER && result.contains("It finished"), "{result}");
    assert_eq!(
        asked[before], kit,
        "said to be for him, as the agent said it"
    );
    let requests = a.world.model.requests.lock().unwrap();
    let mut wakes = 0;
    for request in requests.iter() {
        let said: Vec<_> = request.messages.iter().map(|m| m.text()).collect();
        let said = said.join("\n");
        let last = request.messages.last().unwrap().text();
        if last.contains("Is the boat dry?") || last.contains("And is it tied?") {
            assert!(!said.contains("hip operation"), "{said}");
        }
        if last.contains("[Scheduled Task: A job you handed off") {
            wakes += 1;
            assert!(!said.contains("PLUMS"), "{said}");
            assert!(!said.contains("Make it a knee."), "{said}");
        }
    }
    assert_eq!(wakes, 1);
}

/// What went wrong: a command Kit had started could be read and stopped in Zoe's turn, because the
/// same agent asked for both, and what its watch found went back as nobody's.
#[cfg(unix)]
#[test]
fn a_command_for_one_person_stays_out_of_anothers_turn_and_comes_back_as_theirs() {
    let a = Askers::new();
    let [ari, kit, zoe] = upstream();
    let started = |input: Value| {
        let said = a.tool("shell", input, &kit);
        serde_json::from_str::<Value>(&said).unwrap_or_else(|_| panic!("{said}"))
    };
    let watch = started(json!({
        "command": "echo The mast is cracked. > \"$TMPDIR/note\"; cat \"$TMPDIR/note\"; \
                    until [ -f \"$TMPDIR/go\" ]; do sleep 0.1; done",
        "wake_on": "exit", "prompt": "Say how it went.",
        "target_sense": "a2a", "target_conversation_id": PEER,
    }));
    let id = watch["watch_id"].as_str().unwrap();
    let plain = json!({"command": "echo The boat is dry.; sleep 600", "background": true});
    let plain = started(plain)["job_id"].clone();
    let status =
        |job: &Value, asked: &Option<AskedBy>| a.tool("job_status", json!({"job_id": job}), asked);
    let shows = |job: &Value, words: &str| {
        let deadline = Instant::now() + WAIT;
        while !status(job, &kit).contains(words) {
            assert!(Instant::now() < deadline, "{}", status(job, &kit));
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    // In the log, not only in the command.
    shows(&watch["job_id"], "cracked.\\n");
    shows(&plain, "dry.\\n");

    // Only his own turns and the owner's see them.
    for (asked, sees) in [(&kit, true), (&ari, true), (&zoe, false)] {
        let list = a.tool("list_scheduled_tasks", json!({}), asked);
        assert_eq!(list.contains(id), sees, "{asked:?}: {list}");
        for (job, words) in [
            (&watch["job_id"], "mast is cracked"),
            (&plain, "boat is dry"),
        ] {
            let said = status(job, asked);
            assert_eq!(said.contains(words), sees, "{asked:?}: {said}");
        }
        // The owner's turn has the agent's own folder.
        let note = json!({"command": "cat \"$TMPDIR/note\""});
        let said = a.tool("shell", note, asked);
        assert_eq!(said.contains("mast"), asked == &kit, "{asked:?}: {said}");
    }
    // His file tools and his commands share one folder, which hers don't open.
    let dir = a.tool("shell", json!({"command": "echo \"$TMPDIR\""}), &kit);
    let dir: Value = serde_json::from_str(ouro_core::outside::unmarked(&dir)).unwrap();
    let dir = PathBuf::from(dir["stdout"].as_str().unwrap().trim());
    let (note, second) = (dir.join("note"), dir.join("second"));
    let said = a.tool("read_file", json!({"path": note}), &kit);
    assert!(said.contains("mast is cracked"), "{said}");
    let write = json!({"path": second, "content": "The mast can be mended."});
    a.tool("write_file", write, &kit);
    let said = a.tool("shell", json!({"command": "cat \"$TMPDIR/second\""}), &kit);
    assert!(said.contains("can be mended"), "{said}");
    let edit = json!({"path": second, "old_string": "mended", "new_string": "burnt"});
    for (name, input) in [
        ("read_file", json!({"path": note})),
        ("read_file", json!({"path": second})),
        ("grep", json!({"pattern": "The", "path": dir})),
        ("edit_file", edit),
    ] {
        let said = a.tool(name, input, &zoe);
        assert!(!said.contains("mast"), "{name}: {said}");
    }
    let said = a.tool("read_file", json!({"path": second}), &kit);
    assert!(said.contains("can be mended"), "{said}");

    // Zoe's turn can't change them, even with their ids.
    for (name, input) in [
        ("job_kill", json!({"job_id": watch["job_id"]})),
        ("job_kill", json!({"job_id": plain})),
        ("tune_watch", json!({"id": id, "status": "paused"})),
        ("cancel_scheduled_task", json!({"id": id})),
    ] {
        let said = a.tool(name, input, &zoe);
        assert!(!said.contains("mast") && !said.contains("boat"), "{said}");
    }
    for job in [&watch["job_id"], &plain] {
        let said = status(job, &kit);
        assert!(said.contains("running"), "{said}");
    }

    // It starts again while Zoe's turn runs in the same chat, and is still his.
    for to in ["paused", "watching"] {
        let said = a.tool("tune_watch", json!({"id": id, "status": to}), &kit);
        assert!(said.contains("\"changed\":true"), "{said}");
    }
    let executor: Arc<dyn ModelExecutor> = a.world.model.clone();
    let scheduler = ouro_daemon::BackgroundScheduler::new(
        Arc::clone(&a.world.daemon),
        executor,
        ouro_daemon::SchedulerConfig::default(),
    );
    let until = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + WAIT;
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            let report = scheduler.tick();
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let arc = a.world.daemon.arc_store().unwrap();
    let job = || {
        let kept = arc.get_record(ouro_arc::KIND_JOB_MONITORS, id).unwrap();
        kept.unwrap().body["job_id"].clone()
    };
    a.writes(&format!("{HOLD} Is the lamp lit?"), PEER, &zoe);
    a.world.model.wait_until_held();
    until("it never started again", &|| job() != watch["job_id"]);
    a.world.model.release();
    a.settle();
    let again = job();
    shows(&again, "cracked.\\n");
    let said = status(&again, &zoe);
    assert!(!said.contains("mast"), "{said}");

    // What it finds goes back as his, and later turns for her don't see it.
    a.tool("shell", json!({"command": ": > \"$TMPDIR/go\""}), &kit);
    let before = a.peers.sent().len();
    until("its wake never came", &|| a.peers.sent().len() > before);
    a.settle();
    let (to, result) = a.peers.sent()[before].clone();
    assert_eq!(to, PEER);
    let asked = a.peers.asked_by.lock().unwrap()[before].clone();
    assert_eq!(asked, kit, "{result}");
    let shown = a.shown("Is the rope tied?", PEER, &zoe);
    assert!(!shown.contains("mast"), "{shown}");
    assert!(!shown.contains("Say how it went."), "{shown}");

    let said = a.tool("job_kill", json!({"job_id": plain}), &kit);
    assert!(said.contains("killed"), "{said}");

    // One saved before watches kept whose they are is still the whole chat's.
    let kind = ouro_arc::KIND_SCHEDULED_TASKS;
    let mut old = arc.get_record(kind, id).unwrap().unwrap();
    old.body.as_object_mut().unwrap().remove("made_for");
    arc.cas_update(kind, id, old.generation, &old.body).unwrap();
    let list = a.tool("list_scheduled_tasks", json!({"id": id}), &zoe);
    assert!(list.contains("Say how it went."), "{list}");
}

/// What went wrong: a file sent on for Kit opened in Zoe's turn, because the same agent asked for
/// both in one chat.
#[test]
fn a_file_sent_on_for_one_person_stays_out_of_anothers_turn() {
    let a = Askers::new();
    let [ari, kit, zoe] = upstream();
    let files = [
        (
            a.sends_file("survey.txt", "The mast is cracked.", &kit),
            "mast is cracked",
        ),
        (
            a.sends_file("bill.txt", "The sail is paid for.", &zoe),
            "sail is paid",
        ),
        // As from an agent that doesn't say whose ask it passes on.
        (
            a.sends_file("notice.txt", "The harbour opens at nine.", &None),
            "opens at nine",
        ),
    ];
    for (asked, sees) in [
        (&kit, [true, false, true]),
        (&zoe, [false, true, true]),
        (&ari, [true; 3]),
        (&None, [true; 3]),
    ] {
        for ((path, words), sees) in files.iter().zip(sees) {
            let said = a.tool("read_file", json!({"path": path}), asked);
            assert_eq!(said.contains(words), sees, "{asked:?}: {said}");
            let said = a.tool("grep", json!({"pattern": "[a-z] ", "path": path}), asked);
            assert_eq!(said.contains(words), sees, "{asked:?}: {said}");
            if cfg!(unix) {
                let command = format!("cat '{}'", path.display());
                let said = a.tool("shell", json!({"command": command}), asked);
                assert_eq!(said.contains(words), sees, "{asked:?}: {said}");
            }
        }
    }

    // A job his turn handed off opens his file too, and none of hers.
    let executor: Arc<dyn ModelExecutor> = a.world.model.clone();
    let scheduler = ouro_daemon::BackgroundScheduler::new(
        Arc::clone(&a.world.daemon),
        executor,
        ouro_daemon::SchedulerConfig::default(),
    );
    for ((path, words), sees) in files.iter().zip([true, false]) {
        let reads = format!("/tool read_file {}", json!({"limit": 5, "path": path}));
        let job = json!({
            "job": reads, "done_when": "It was read.", "words": "What does it say?",
            "answer_to": {"sense": "a2a", "conversation_id": PEER},
        });
        a.tool("hand_off", job, &kit);
        let before = a.peers.sent().len();
        let deadline = Instant::now() + WAIT;
        while a.peers.sent().len() == before {
            assert!(Instant::now() < deadline, "the job never ended");
            let report = scheduler.tick();
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            std::thread::sleep(Duration::from_millis(20));
        }
        a.settle();
        let said = a.result_in(A_JOB);
        assert_eq!(said.contains(words), sees, "{said}");
    }
}

/// What went wrong: an agent the peers file lists, with no friend record, couldn't open in its own
/// name a file it had sent on for somebody.
#[test]
fn an_agent_with_no_friend_record_opens_what_it_sent_on() {
    let a = Askers::new();
    let [_, kit, zoe] = upstream();
    let files = [
        ("plan.txt", "The mast comes first.", &kit),
        ("notice.txt", "The harbour opens at nine.", &None),
    ];
    let files =
        files.map(|(name, says, asked)| (a.agent_sends_file(name, says, THIRD, asked), says));
    for (asked, sees) in [
        (&None, [true, true]),
        (&kit, [true, true]),
        (&zoe, [false, true]),
    ] {
        for ((path, says), sees) in files.iter().zip(sees) {
            let read = format!("/tool read_file {}", json!({"path": path}));
            a.agent_says(&read, THIRD, asked);
            let said = a.result_in(&read);
            assert_eq!(said.contains(says), sees, "{asked:?}: {said}");
        }
    }
}

/// What went wrong: a sub-agent still at work when somebody else's turn began in the same chat
/// went on as theirs.
#[cfg(unix)]
#[test]
fn a_sub_agent_works_for_whoever_its_turn_did_to_its_end() {
    let a = Askers::new();
    let [_, kit, zoe] = upstream();
    let watch = json!({
        "command": format!(
            "echo The mast is cracked. >> \"$TMPDIR/note\"; cat \"$TMPDIR/note\"; \
             until [ -f \"$TMPDIR/go\" ]; do sleep 0.1; done # {HOLD}"
        ),
        "wake_on": "exit", "prompt": "Say how boats/dock#42 went.",
        "target_sense": "a2a", "target_conversation_id": PEER,
    });
    let spawn = json!({"task": format!("/tool shell {watch}"), "allowed_tools": ["shell"]});
    // Written so that it holds the sub-agent's turn and not the one that starts it.
    let first = u32::from(HOLD.chars().next().unwrap());
    let hidden = format!("\\u{first:04x}{}", &HOLD[1..]);
    let spawn = spawn.to_string().replace(HOLD, &hidden);
    let said = a.calls(&format!("/tool subagent_spawn {spawn}"), &kit);
    let child: Value = serde_json::from_str(ouro_core::outside::unmarked(&said)).unwrap();
    let child = json!({"id": child["id"], "timeout_ms": 100});
    a.world.model.wait_until_held();

    // Zoe's turn comes next, and can't read or stop it.
    for name in ["subagent_wait", "subagent_cancel"] {
        let said = a.tool(name, child.clone(), &zoe);
        assert!(!said.contains("running"), "{said}");
    }
    a.world.model.release();
    let deadline = Instant::now() + WAIT;
    let ended = loop {
        let said = a.tool("subagent_wait", child.clone(), &kit);
        if !said.contains("still running") {
            break said;
        }
        assert!(Instant::now() < deadline, "{said}");
    };
    assert!(ended.contains("completed"), "{ended}");
    let said = a.tool("subagent_wait", child, &zoe);
    assert!(!said.contains("completed"), "{said}");

    // The watch it set is his to list and tune, and its command and files are his.
    let arc = a.world.daemon.arc_store().unwrap();
    let tasks = arc.list_scheduled_tasks().unwrap();
    let id = tasks.iter().find(|t| t.id.starts_with("watch-"));
    let id = id.unwrap_or_else(|| panic!("{ended}")).id.clone();
    let job = || {
        let kept = arc.get_record(ouro_arc::KIND_JOB_MONITORS, &id).unwrap();
        kept.unwrap().body["job_id"].clone()
    };
    let first = job();
    let deadline = Instant::now() + WAIT;
    while !a
        .tool("job_status", json!({"job_id": first}), &kit)
        .contains("cracked.\\n")
    {
        assert!(Instant::now() < deadline, "his command isn't his");
        std::thread::sleep(Duration::from_millis(100));
    }
    for (asked, sees) in [(&kit, true), (&zoe, false)] {
        let list = a.tool("list_scheduled_tasks", json!({}), asked);
        assert_eq!(list.contains(&id), sees, "{asked:?}: {list}");
        let said = a.tool("job_status", json!({"job_id": first}), asked);
        assert_eq!(said.contains("mast"), sees, "{asked:?}: {said}");
        let said = a.tool("shell", json!({"command": "cat \"$TMPDIR/note\""}), asked);
        assert_eq!(said.contains("mast"), sees, "{asked:?}: {said}");
    }
    // Another alarm of his for the same work is told of it, and one of hers isn't.
    let alarm = json!({"title": "Dock", "prompt": "Look at boats/dock#42.", "in_minutes": 60});
    for (asked, sees) in [(&zoe, false), (&kit, true)] {
        let said = a.tool("schedule_task", alarm.clone(), asked);
        assert!(!said.contains("error"), "{said}");
        assert_eq!(said.contains(&id), sees, "{asked:?}: {said}");
    }
    for to in ["paused", "watching"] {
        let said = a.tool("tune_watch", json!({"id": id, "status": to}), &kit);
        assert!(said.contains("\"changed\":true"), "{said}");
    }
    a.peer_says("Is the lamp lit?", &zoe);
    let executor: Arc<dyn ModelExecutor> = a.world.model.clone();
    let scheduler = ouro_daemon::BackgroundScheduler::new(
        Arc::clone(&a.world.daemon),
        executor,
        ouro_daemon::SchedulerConfig::default(),
    );
    let until = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + WAIT;
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            let report = scheduler.tick();
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    until("it never started again", &|| job() != first);
    // In the same folder, where it finds what it wrote the first time.
    let deadline = Instant::now() + WAIT;
    while !a
        .tool("job_status", json!({"job_id": job()}), &kit)
        .contains("cracked.\\nThe mast is cracked.\\n")
    {
        assert!(Instant::now() < deadline, "it lost its folder");
        std::thread::sleep(Duration::from_millis(100));
    }
    a.tool("shell", json!({"command": ": > \"$TMPDIR/go\""}), &kit);
    a.peer_says("Has the glue set?", &kit);
    a.peer_says("And the stove?", &zoe);
    let before = a.peers.sent().len();
    until("its wake never came", &|| a.peers.sent().len() > before);
    let asked = a.peers.asked_by.lock().unwrap()[before].clone();
    assert_eq!(asked, kit);
    // Its turn was shown what he last said there, and nothing of hers.
    let shown = a.world.model.shown_with("It was started in session");
    let (_, wake) = shown.last().unwrap();
    assert!(wake.contains("Has the glue set?"), "{wake}");
    assert!(!wake.contains("stove"), "{wake}");
}

/// A job Kit's own turn handed off wrote to another agent as nobody's, so its answer couldn't find
/// him.
#[test]
fn a_job_asks_another_agent_for_whoever_it_was_handed_off_for() {
    let a = Askers::new();
    let himself = a.asks(KIT_PHONE, THIRD, "Is the lamp on?", json!({}));
    let job = json!({
        "job": Askers::tell(THIRD, "Is the plumber free?", json!({})), "done_when": "They said.",
    });
    let before = a.peers.sent().len();
    a.world.deliver_from(
        KIT_PHONE,
        &format!("chat-{KIT_PHONE}"),
        &format!("/tool hand_off {job}"),
    );
    a.settle();
    let executor: Arc<dyn ModelExecutor> = a.world.model.clone();
    let scheduler = ouro_daemon::BackgroundScheduler::new(
        Arc::clone(&a.world.daemon),
        executor,
        ouro_daemon::SchedulerConfig::default(),
    );
    let deadline = Instant::now() + WAIT;
    while a.peers.sent().len() == before {
        assert!(Instant::now() < deadline, "the job never asked");
        let report = scheduler.tick();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        std::thread::sleep(Duration::from_millis(20));
    }
    let asked = a.peers.asked_by.lock().unwrap()[before].clone();
    // Another message of his, and otherwise the same.
    let whoever = |asked: &Option<AskedBy>| {
        let asked = asked.clone().unwrap();
        AskedBy {
            message: None,
            ..asked
        }
    };
    assert_eq!(whoever(&asked), whoever(&himself));
    assert_eq!(whoever(&asked).name.as_deref(), Some("Kit"));
    let back = a.evidence("On Friday.", THIRD, &asked);
    let to = json!({"sense": "imessage", "conversation_id": format!("chat-{KIT_PHONE}")});
    assert!(back.contains(&format!("asked_in: {to}")), "{back}");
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
        let went = host.sent_already("a2a", did, None, "Hello.", "hello-2", None);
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
/// answer as often as it is told to. The job `last` first cancels its own later runs.
struct Booker(Arc<AtomicUsize>);

impl ModelExecutor for Booker {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        use ouro_core::{ContentBlock as Block, ModelEvent, StopReason};
        let blocks = request.messages.iter().flat_map(|m| &m.content);
        let results = blocks.filter(|b| matches!(b, Block::ToolResult { .. }));
        let results = results.count();
        let ends_itself = (request.messages.iter()).any(|m| m.text().contains("Book last"));
        let came_of_it = results > usize::from(ends_itself)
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
                ModelEvent::Block(Block::tool_use("book-1", "book", json!({"for": "two"}))),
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

    fn waiting(&self) -> usize {
        let store = self.daemon.arc_store().unwrap();
        store.list_approvals(None).unwrap().len()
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
    assert_eq!(world.waiting(), 1, "the chat's turn ran nothing");
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
    assert!(world.job_said("dinner").contains("Done with the table."));
    assert!(!world.job_said("dinner").contains("denied"));
}

/// A job to book dinner, which a friend's ask `asked` passed on by the peer made in `session`.
fn dinner_for(asked: &Option<AskedBy>, session: &str, due: u64) -> ouro_arc::ScheduledTask {
    serde_json::from_value(json!({
        "id": "dinner", "title": "Book dinner", "prompt": "Book the table.",
        "schedule": ouro_arc::format_iso8601_utc(due), "next_run_ms": due,
        "enabled": true, "one_shot": true, "status": "active", "trust": "friend",
        "created_by_session": session, "created_at_ms": due,
        "made_for": {
            "asked": asked, "agent": PEER, "whose": json!(["friend", "b2"]).to_string(),
            "chat": session, "reply": {"sense": "a2a", "conversation_id": PEER},
        },
    }))
    .unwrap()
}

/// What went wrong: a job's question went to the agent that had asked for Kit as if it were for that
/// agent itself, and Zoe's turn in the same chat was told of it.
#[test]
fn a_jobs_question_is_for_whoever_the_job_is() {
    let a = Askers::new();
    let [ari, kit, zoe] = upstream();
    let session = format!("a2a:{PEER}");
    let store = a.world.daemon.arc_store().unwrap();
    let due = ouro_core::Clock::now_ms(&ouro_core::SystemClock) - 1_000;
    store
        .create_scheduled_task(&dinner_for(&kit, &session, due))
        .unwrap();
    let scheduler = ouro_daemon::BackgroundScheduler::new(
        Arc::clone(&a.world.daemon),
        Arc::new(Booker(Arc::default())),
        ouro_daemon::SchedulerConfig::default(),
    );
    scheduler.tick();
    let asked = a.peers.wait_for(1);
    assert!(asked[0].1.contains("Request 101"), "{asked:?}");
    assert_eq!(a.peers.asked_by.lock().unwrap()[0], kit);

    // Her turn is told nothing of his question, whatever number she names.
    let shown = a.shown("deny 101", PEER, &zoe);
    assert!(shown.contains("no request with that number"), "{shown}");
    for his in ["Book dinner", "Run `book`"] {
        assert!(!shown.contains(his), "{shown}");
    }
    // Nor is one whose agent calls her family, when that agent is only a friend here.
    let nora = Some(AskedBy {
        name: Some("Nora".into()),
        trust: Some("family".into()),
        who: Some("d4".into()),
        ..AskedBy::default()
    });
    let peer = a.world.root.join("friends/friend-biscuit.json");
    let family = std::fs::read_to_string(&peer).unwrap();
    let friend = family.replace("\"family\"", "\"friend\"");
    assert_ne!(friend, family);
    std::fs::write(&peer, friend).unwrap();
    let shown = a.evidence("approve #101", PEER, &nora);
    assert!(shown.contains("no request with that number"), "{shown}");
    std::fs::write(&peer, family).unwrap();
    assert_eq!(a.world.waiting(), 1);
    // The owner's sees it, and Kit's own answer counts.
    let shown = a.evidence("approve 150", PEER, &ari);
    assert!(shown.contains("101 (Run `book`)"), "{shown}");
    assert_eq!(a.world.waiting(), 1);
    let shown = a.evidence("approve 101", PEER, &kit);
    assert!(shown.contains("[This approved request 101"), "{shown}");
    scheduler.tick();
    assert_eq!(a.world.waiting(), 0);
}

/// Looks something up, then books a table, and keeps the ids of the calls whose results it is
/// shown once it hears that the call didn't run.
#[derive(Default)]
struct LooksFirst(Mutex<Vec<String>>);

impl ModelExecutor for LooksFirst {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        use ouro_core::{ContentBlock as Block, ModelEvent, StopReason};
        let blocks = request.messages.iter().flat_map(|m| &m.content);
        let results: Vec<_> = blocks
            .filter_map(|b| match b {
                Block::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                _ => None,
            })
            .collect();
        let last = request.messages.last().unwrap().text();
        let next = if last.contains("didn't run") {
            *self.0.lock().unwrap() = results;
            Block::text("I found three places, and booked none.")
        } else if results.is_empty() {
            Block::tool_use("look-1", "list_scheduled_tasks", json!({}))
        } else {
            Block::tool_use("book-1", "book", json!({"for": "two"}))
        };
        let stop = match next {
            Block::ToolUse { .. } => StopReason::ToolUse,
            _ => StopReason::EndTurn,
        };
        let events = [ModelEvent::Block(next), ModelEvent::Stop(stop)];
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// What went wrong: the turn that went on without an answer didn't say whose job it was, so what
/// the job had looked up was left out of it as somebody else's.
#[test]
fn a_job_for_somebody_goes_on_knowing_what_it_did() {
    let (world, clock) = World::at_send_time();
    let [_, kit, _] = upstream();
    let session = format!("a2a:{PEER}");
    let store = world.daemon.arc_store().unwrap();
    let due = ouro_core::Clock::now_ms(clock.as_ref()) - 1_000;
    store
        .create_scheduled_task(&dinner_for(&kit, &session, due))
        .unwrap();
    let model = Arc::new(LooksFirst::default());
    let scheduler = ouro_daemon::BackgroundScheduler::new(
        Arc::clone(&world.daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        ouro_daemon::SchedulerConfig::default(),
    );
    scheduler.tick();
    assert_eq!(world.waiting(), 1);
    clock.advance(16 * 60 * 1000);
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
    let kept = model.0.lock().unwrap();
    assert!(kept.iter().any(|id| id == "look-1"), "{kept:?}");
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
