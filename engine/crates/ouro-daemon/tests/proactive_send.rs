//! A proactive send is written into the conversation it went to, once, so the next turn there
//! knows what the agent said. Covers `send_message` and the Control API's send endpoint, over a
//! real sense host with a plugin connected to it.

use crate::quiet_looks::build_sense_host;
use crate::turn_watchdog::{self, step};
use ouro_core::{
    CancelToken, Clock, ModelError, ModelExecutor, ModelRequest, ModelStream, Role, Trust,
};
use ouro_core::{Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome};
use ouro_daemon::{
    ControlConfig, ControlServer, Daemon, SyntheticModel, TurnRequest, ensure_sense_token,
};
use ouro_mind::LaneName;
use ouro_sense_host::host::Host;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionResult, Capabilities, ClientConfig, ContentBlock,
    DeliveryReceipt, InboundParams, NullSink, OutboundParams, ReactionParams, RpcError,
    SenseClient, SenseHandler, code,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = crate::patience::PATIENCE;
/// How long a held turn waits to be let go: longer than the test's own waits, each up to `WAIT`,
/// add up to. It only ends a test that failed before letting its turn go.
const PARKED: Duration = Duration::from_secs(600);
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
                "ahp": {"enabled": true},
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
    /// Who the phone says is in every chat; it can't say while this is `None`.
    people: Mutex<Option<Value>>,
    arrived: Condvar,
    /// Refuses everything, while it is set.
    refuses: std::sync::atomic::AtomicBool,
    /// Takes everything without saying that it arrived, while it is set.
    unconfirmed: std::sync::atomic::AtomicBool,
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
    fn execute_action(&self, req: &ActionRequest) -> ActionResult {
        assert_eq!(req.action, ActionName::PlacePeople);
        match self.people.lock().unwrap().clone() {
            Some(people) => ActionResult::ok(&req.request_id, json!({"people": people})),
            None => ActionResult::error(&req.request_id, RpcError::new(code::TERMINAL, "no list")),
        }
    }

    fn reaction(&self, params: ReactionParams) -> Result<DeliveryReceipt, RpcError> {
        self.reactions.lock().unwrap().push(params);
        Ok(DeliveryReceipt {
            external_message_id: "tap-1".into(),
            delivered_at: 1_000,
            other_message_ids: vec![],
        })
    }

    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if self.refuses.load(Ordering::SeqCst) {
            let mut error = RpcError::new(code::TERMINAL, "that can't be sent here");
            error.data = Some(json!({"nothing_sent": true}));
            return Err(error);
        }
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
        let delivered_at = match self.unconfirmed.load(Ordering::SeqCst) {
            true => ouro_sense_sdk::DELIVERY_UNCONFIRMED,
            false => 1_000,
        };
        Ok(DeliveryReceipt {
            external_message_id,
            delivered_at,
            other_message_ids: vec![],
        })
    }
}

#[derive(Default)]
struct Hold {
    waiting: bool,
    released: bool,
}

/// The model takes no pictures while these words are in front of it.
const NO_PICTURES: &str = "Look at it on paper.";
/// A model refuses a message with this, and fails on one with the other.
const REFUSED: &str = "Under 80 a head, or it's off.";
const BROKEN: &str = "Only if they have a terrace.";
/// How a turn is shown what it would have missed.
const MEANWHILE: &str = "wrote this in the chat meanwhile";

/// How a turn that looks at a yes is told to let it run.
const STILL_GOES: &str = "call `ask_for_yes` with `still_goes` true and `request` \"";

/// What a chat's turn does with a request for a yes that is brought to it.
#[derive(Clone, Copy)]
enum Brought {
    /// Asks for it, and ends with these words.
    Asks(&'static str),
    /// Books a table of its own first, which needs a yes too, and then asks.
    BooksFirst,
    /// Only says this.
    Says(&'static str),
    Fails,
    Refuses,
    /// Asks for it, and holds it back once more was said.
    HoldsBack,
    /// Asks for it, and once more was said, takes until [`SeeingModel::release`] to let it run.
    LooksLong,
    /// Asks for it, and once more was said, never comes to an answer about it.
    NeverLooks,
}

/// The synthetic model, keeping every request it is sent.
#[derive(Default)]
struct SeeingModel {
    requests: Mutex<Vec<ModelRequest>>,
    after_hold: Mutex<Option<ouro_mind::testing::ScriptedModel>>,
    /// [`Brought::Asks`] and says nothing more, unless set.
    brought: Mutex<Option<Brought>>,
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
        // The quick question about the chat (`room.rs`) is no turn of its own.
        if request.lane.as_str() == "inner" && request.tools.is_empty() {
            let events = [
                ouro_core::ModelEvent::TextDelta("B".into()),
                ouro_core::ModelEvent::Stop(ouro_core::StopReason::EndTurn),
            ];
            return Ok(Box::new(events.into_iter().map(Ok)));
        }
        self.requests.lock().unwrap().push(request.clone());
        if let Some(model) = self.after_hold.lock().unwrap().as_ref() {
            return model.complete(request, cancel);
        }
        let brought = *self.brought.lock().unwrap();
        let looks_long = matches!(brought, Some(Brought::LooksLong));
        let held = request.messages.last().is_some_and(|m| {
            m.role == Role::User
                && (said(&m.text()).contains(HOLD) || looks_long && m.text().contains(STILL_GOES))
        });
        if held {
            let mut hold = self.hold.lock().unwrap();
            hold.waiting = true;
            self.hold_changed.notify_all();
            let _released = self
                .hold_changed
                .wait_timeout_while(hold, PARKED, |h| !h.released)
                .unwrap();
        }
        if let Some(said) = request.messages.last().filter(|m| m.role == Role::User) {
            let said = said.text();
            let shown = said.contains(MEANWHILE);
            let mut blocks = request.messages.iter().flat_map(|m| &m.content);
            let has_picture = |b: &_| matches!(b, ouro_core::ContentBlock::Media { .. });
            let words = request
                .messages
                .iter()
                .any(|m| m.text().contains(NO_PICTURES));
            if words && blocks.any(has_picture) {
                return Err(ModelError::InvalidRequest("no pictures".into()));
            }
            if said.contains(REFUSED) {
                return Err(ModelError::Refused("cyber".into()));
            }
            if said.contains(BROKEN) && !shown {
                return Err(ModelError::Invalid("no answer today".into()));
            }
        }
        if crate::boot::is_still_asked(request) {
            let goes = request.messages.last().unwrap().text();
            let goes = ["Nice weather.", r#""party":"#]
                .iter()
                .any(|s| goes.contains(s));
            let says = ouro_core::ModelEvent::TextDelta(if goes { "RUN" } else { "STOP" }.into());
            let stop = ouro_core::ModelEvent::Stop(ouro_core::StopReason::EndTurn);
            return Ok(Box::new([Ok(says), Ok(stop)].into_iter()));
        }
        let brought = brought.unwrap_or(Brought::Asks("NO_REPLY"));
        if let Some(events) = answers_brought(request, brought)? {
            return Ok(Box::new(events.into_iter().map(Ok)));
        }
        if let Some(reply_to) = update_call(request) {
            if request
                .messages
                .last()
                .is_some_and(|m| m.text().contains("[read joined]"))
            {
                let read = cancel.take_steering();
                assert!(
                    read.iter().any(|text| text.contains("also check Friday")),
                    "{read:?}"
                );
            }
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

/// What a turn does that was just brought requests for a yes, or has just asked for them.
fn answers_brought(
    request: &ModelRequest,
    brought: Brought,
) -> Result<Option<Vec<ouro_core::ModelEvent>>, ModelError> {
    use ouro_core::{ContentBlock as Block, ModelEvent, StopReason};
    let Some(last) = request.messages.last() else {
        return Ok(None);
    };
    let says = |text: &str| {
        let text = ModelEvent::TextDelta(text.into());
        Ok(Some(vec![text, ModelEvent::Stop(StopReason::EndTurn)]))
    };
    let text = last.text();
    let ids = text.split("call `ask_for_yes` with `request` \"").skip(1);
    let ids: Vec<_> = ids.filter_map(|rest| rest.split('"').next()).collect();
    if let Some(rest) = text.split(STILL_GOES).nth(1) {
        if matches!(brought, Brought::NeverLooks) {
            return Err(ModelError::Invalid("no answer today".into()));
        }
        if matches!(brought, Brought::HoldsBack) {
            return says("Not at that price.");
        }
        let input = json!({"request": rest.split('"').next(), "still_goes": true});
        return Ok(Some(vec![
            ModelEvent::Block(Block::tool_use("goes-1", "ask_for_yes", input)),
            ModelEvent::Stop(StopReason::ToolUse),
        ]));
    }
    let brought = match brought {
        Brought::HoldsBack | Brought::LooksLong | Brought::NeverLooks => Brought::Asks("NO_REPLY"),
        other => other,
    };
    match brought {
        Brought::Fails if !ids.is_empty() => Err(ModelError::Invalid("no answer today".into())),
        Brought::Refuses
            if !ids.is_empty()
                || ["[brought here by", "[blocked here;"]
                    .iter()
                    .any(|news| text.contains(news))
                    && text.contains("stopped before it was done") =>
        {
            Err(ModelError::Refused("cyber".into()))
        }
        Brought::Says(words) if !ids.is_empty() => says(words),
        Brought::BooksFirst if !ids.is_empty() => Ok(Some(vec![
            ModelEvent::Block(Block::tool_use("first-1", "book", json!({"for": "six"}))),
            ModelEvent::Stop(StopReason::ToolUse),
        ])),
        Brought::BooksFirst if last.content.iter().any(|b| {
            matches!(b, Block::ToolResult { tool_use_id, .. } if tool_use_id == "first-1")
        }) =>
        {
            let asks = "call `ask_for_yes` with `request` \"";
            let said = request.messages.iter().map(ouro_core::Message::text);
            let facts = said.into_iter().find(|text| text.contains(asks)).unwrap();
            let id = facts.split(asks).nth(1).unwrap().split('"').next();
            let input = json!({"request": id});
            Ok(Some(vec![
                ModelEvent::Block(Block::tool_use("yes-1", "ask_for_yes", input)),
                ModelEvent::Stop(StopReason::ToolUse),
            ]))
        }
        Brought::Asks(_) if !ids.is_empty() => {
            let call = |id: &&str| {
                let input = json!({"request": id});
                ModelEvent::Block(Block::tool_use(format!("yes-{id}"), "ask_for_yes", input))
            };
            let mut events: Vec<_> = ids.iter().map(call).collect();
            events.push(ModelEvent::Stop(StopReason::ToolUse));
            Ok(Some(events))
        }
        Brought::Asks(words) if last.content.iter().any(|b| {
            matches!(b, Block::ToolResult { tool_use_id, .. } if tool_use_id.starts_with("yes-"))
        }) =>
        {
            says(words)
        }
        _ => Ok(None),
    }
}

/// Books a table, once a person approved it.
struct Book;

impl ToolExecutor for Book {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("book", "Book a table.", json!({"type": "object"}))
                .with_effect(Effect::Consequential, true)
                .in_chat(),
            ToolDescriptor::new("menu", "Read the menu.", json!({"type": "object"})),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        if call.name == "menu" {
            return ToolOutcome::ok("soup and bread");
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
                media_upload: true,
                actions: vec![ActionName::PlacePeople.as_str().into()],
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

#[test]
fn a_late_a2a_acknowledgment_is_unconfirmed_then_peek_confirms_without_resending() {
    use ouro_arc::{MomentKind, SideEffectStatus};
    use sense_a2a::{A2AHandler, A2AIdentity, PeerEndpoint, ShutdownSignal};
    use std::collections::HashMap;
    use std::sync::mpsc;

    struct Delayed {
        handler: A2AHandler,
        release: Mutex<mpsc::Receiver<()>>,
        sent: Mutex<Vec<String>>,
    }
    impl SenseHandler for Delayed {
        fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            self.sent.lock().unwrap().push(p.text.clone());
            let result = self.handler.outbound(p);
            self.release.lock().unwrap().recv_timeout(WAIT).unwrap();
            result
        }
        fn outbound_receipt(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            self.handler.outbound_receipt(p)
        }
    }
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}/a2a", server.server_addr());
    let received = Arc::new(AtomicUsize::new(0));
    let counted = received.clone();
    let (stop, stopped) = mpsc::channel();
    let peer = std::thread::spawn(move || {
        let mut request = server.recv_timeout(WAIT).unwrap().unwrap();
        let mut body = String::new();
        request.as_reader().read_to_string(&mut body).unwrap();
        let request_body: Value = serde_json::from_str(&body).unwrap();
        counted.fetch_add(1, Ordering::SeqCst);
        request
            .respond(tiny_http::Response::from_string(
                json!({
                    "jsonrpc":"2.0", "id":request_body["id"],
                    "result":{"status":{"state":"TASK_STATE_SUBMITTED"}}
                })
                .to_string(),
            ))
            .unwrap();
        // Keep the address alive to notice an accidental receipt-check resend.
        while matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Empty)) {
            if let Some(request) = server.recv_timeout(Duration::from_millis(100)).unwrap() {
                counted.fetch_add(1, Ordering::SeqCst);
                request
                    .respond(tiny_http::Response::from_string("{}"))
                    .unwrap();
            }
        }
    });
    let world = World::new();
    let host = world.daemon.sense_host().unwrap();
    let did = A2AIdentity::generate().unwrap().did;
    let handler = A2AHandler::new(
        A2AIdentity::generate().unwrap(),
        HashMap::from([(
            did.clone(),
            PeerEndpoint {
                peer_did: did.clone(),
                name: None,
                direct_url: Some(url),
            },
        )]),
        None,
        Arc::new(ShutdownSignal::default()),
        Arc::new(NullSink),
    );
    let (release, wait) = mpsc::channel();
    let delayed = Arc::new(Delayed {
        handler,
        release: Mutex::new(wait),
        sent: Mutex::new(vec![]),
    });
    let (_, token) = ensure_sense_token(&world.root, "a2a").unwrap();
    let plugin = connect(&host, "a2a", &token, delayed.clone());
    let call = |id: &str, name: &str, input: Value| {
        let model = Arc::new(SeeingModel::default());
        let mut req = TurnRequest::new("synthetic-sender", &format!("/tool {name} {input}"));
        req.trust = Trust::Family;
        req.inbound_key = Some(id.into());
        world.daemon.run_turn_arc(&req, model.clone()).unwrap();
        let requests = model.requests.lock().unwrap();
        requests
            .last()
            .unwrap()
            .messages
            .iter()
            .rev()
            .flat_map(|m| &m.content)
            .find_map(|block| match block {
                ouro_core::ContentBlock::ToolResult {
                    is_error, content, ..
                } => Some((*is_error, content.clone())),
                _ => None,
            })
            .unwrap()
    };
    let session = format!("a2a:{did}");
    let (error, result) = call(
        "late-send",
        "send_message",
        json!({
            "sense":"a2a", "conversation_id":did, "text":"Synthetic dinner update."
        }),
    );
    release.send(()).unwrap();
    assert!(error && result.contains("delivery unconfirmed"), "{result}");
    assert!(result.contains("may already have arrived"), "{result}");
    assert!(result.contains("Do not resend before checking"), "{result}");
    assert!(!result.contains("failed to deliver"), "{result}");
    let store = world.daemon.arc_store().unwrap();
    let first = store.checked_sends(&session).unwrap();
    let sent = delayed.sent.lock().unwrap()[0].clone();
    assert!(sent.starts_with("Synthetic dinner update."), "{sent}");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].kind, MomentKind::Unconfirmed);
    let key = first[0].key.clone();
    assert_eq!(
        store.get_side_effect(&key).unwrap().unwrap().status,
        SideEffectStatus::Unknown
    );
    for id in ["confirm", "confirm-again"] {
        let (error, result) = call(id, "peek_session", json!({"session":session}));
        assert!(!error, "{result}");
        let peek: Value = serde_json::from_str(&result).unwrap();
        let entries = peek["newest_first"].as_array().unwrap();
        assert_eq!(entries.len(), 1, "{peek}");
        assert_eq!(entries[0]["kind"], "sent", "{peek}");
        assert_eq!(entries[0]["text"].as_str(), Some(sent.as_str()));
        assert!(entries[0]["id"].as_str().unwrap().starts_with("direct:"));
        eprintln!("peek_session: {peek}");
    }
    let confirmed = store.checked_sends(&session).unwrap();
    assert_eq!(confirmed[0].at_ms, first[0].at_ms);
    assert_eq!(confirmed[0].key, key);
    assert_eq!(
        store.get_side_effect(&key).unwrap().unwrap().status,
        SideEffectStatus::Receipt
    );
    assert_eq!(received.load(Ordering::SeqCst), 1);
    assert_eq!(delayed.sent.lock().unwrap().len(), 1);
    eprintln!("send_message: {result}; synthetic peer received once");
    plugin.shutdown();
    stop.send(()).unwrap();
    peer.join().unwrap();
}

#[test]
fn a_late_text_only_a2a_receipt_does_not_tell_a_guest_that_files_arrived() {
    struct TextOnly;
    impl SenseHandler for TextOnly {
        fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            Err(RpcError::new(
                code::UNCONFIRMED,
                "synthetic late acknowledgment",
            ))
        }
        fn outbound_receipt(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            Ok(DeliveryReceipt {
                external_message_id: format!("a2a-text-only:direct:{}", p.idempotency_key),
                delivered_at: 1_000,
                other_message_ids: vec![],
            })
        }
    }
    let world = World::new();
    let host = world.daemon.sense_host().unwrap();
    let (_, token) = ensure_sense_token(&world.root, "a2a").unwrap();
    let plugin = connect(&host, "a2a", &token, Arc::new(TextOnly));
    let file = world.root.join("private-filename.txt");
    std::fs::write(&file, "synthetic file").unwrap();
    let call = json!({
        "sense":"a2a", "conversation_id":PEER, "text":"Synthetic caption.",
        "attachments":[file]
    });
    let mut req = TurnRequest::new("synthetic-sender", &format!("/tool send_message {call}"));
    req.trust = Trust::Family;
    world
        .daemon
        .run_turn_arc(&req, world.model.clone())
        .unwrap();
    let session = format!("a2a:{PEER}");
    let before = world
        .daemon
        .arc_store()
        .unwrap()
        .checked_sends(&session)
        .unwrap();
    assert_eq!(before[0].kind, ouro_arc::MomentKind::Unconfirmed);
    let confirmed = host.check_sends(&session).unwrap();
    assert_eq!(confirmed[0].kind, ouro_arc::MomentKind::Sent);
    assert!(
        confirmed[0].text.contains("files were not delivered"),
        "{confirmed:?}"
    );
    let mut req = TurnRequest::new(&session, "What arrived?");
    req.trust = Trust::Friend;
    let model = Arc::new(SeeingModel::default());
    world.daemon.run_turn_arc(&req, model.clone()).unwrap();
    let requests = model.requests.lock().unwrap();
    let shown = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
    assert!(shown.contains("files were not delivered"), "{shown}");
    assert!(!shown.contains("[you sent a file here]"), "{shown}");
    assert!(!shown.contains("private-filename.txt"), "{shown}");
    assert!(!shown.contains("from synthetic-sender"), "{shown}");
    plugin.shutdown();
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
    // Theirs and the one in the group. The call beside the count says who wrote.
    let told = "- chats where someone wrote and got no turn since you last looked: 2. `peek_session {\"since\":\"stranger:";
    assert!(family.contains(told), "{family}");
    assert!(!family.contains("is this the assistant"), "{family}");
    assert!(!family.contains("that rested"), "{family}");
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
        Self::in_dir_for_sense(dir, clock, "imessage")
    }

    fn in_dir_for_sense(
        dir: tempfile::TempDir,
        clock: Arc<dyn ouro_core::Clock>,
        sense: &str,
    ) -> Self {
        Self::hosted(dir, clock, sense, |daemon, model| {
            build_sense_host(daemon, model, LaneName::Outward, vec![]).unwrap()
        })
    }

    /// With the sense host that `host` makes.
    fn hosted(
        dir: tempfile::TempDir,
        clock: Arc<dyn ouro_core::Clock>,
        sense: &str,
        host: impl FnOnce(Arc<Daemon>, Arc<SeeingModel>) -> Host,
    ) -> Self {
        let root = bundle(dir.path());
        if sense == "a2a" {
            let path = root.join("agent.json");
            let mut agent: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            agent["senses"] = json!({"cli": {"enabled": true}, "a2a": {"enabled": true}});
            std::fs::write(path, agent.to_string()).unwrap();
        }
        let daemon = Arc::new(
            Daemon::open(&root)
                .unwrap()
                .with_clock(clock)
                .with_extra_tools(Arc::new(Book)),
        );
        let model = Arc::new(SeeingModel::default());
        let host = host(Arc::clone(&daemon), Arc::clone(&model));
        // A control server would attach it too, and start a scheduler that takes the due tasks a
        // test means to run with its own.
        daemon.attach_sense_host(host.clone());
        let (_, token) = ensure_sense_token(&root, sense).unwrap();
        let outbox = Arc::new(Outbox::default());
        let plugin = connect(&host, sense, &token, Arc::clone(&outbox));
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
        self.send_message_via(session, "imessage", conversation_id, text)
    }

    fn send_message_via(
        &self,
        session: &str,
        sense: &str,
        conversation_id: &str,
        text: &str,
    ) -> String {
        let call = json!({"sense": sense, "conversation_id": conversation_id, "text": text});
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
        self.sends_from(sender, conversation_id, text, Vec::new())
    }

    fn sends_from(
        &self,
        sender: &str,
        conversation_id: &str,
        text: &str,
        attachments: Vec<ouro_sense_sdk::AttachmentRef>,
    ) -> bool {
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
                attachments,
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
        let path = self.root.join("state").join("sessions").join(format!(
            "{}.history.json",
            ouro_arc::session_file_stem(session)
        ));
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

struct ReceiptWriteLock {
    db: PathBuf,
    outbox: Arc<Outbox>,
    release: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl SenseHandler for ReceiptWriteLock {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let db = rusqlite::Connection::open(&self.db).unwrap();
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        let pending = self.db.with_extension("receipts");
        let release = std::thread::spawn(move || {
            let until = Instant::now() + WAIT;
            while !pending.is_dir() {
                assert!(
                    Instant::now() < until,
                    "no durable receipt after the failed write"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            // The file is fsynced and published before the retry waits on this lock.
            while !std::fs::read_dir(&pending).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|ext| ext == "json")
            }) {
                assert!(Instant::now() < until);
                std::thread::sleep(Duration::from_millis(10));
            }
            db.execute_batch("COMMIT").unwrap();
        });
        *self.release.lock().unwrap() = Some(release);
        let mut receipt = self.outbox.outbound(params)?;
        receipt.other_message_ids = vec!["a2a-part-2".into()];
        Ok(receipt)
    }
}

fn receipt_doctor(daemon: &Daemon) -> Value {
    let live = daemon.status().unwrap();
    let mut doctor = daemon.doctor();
    ouro_daemon::nerves::imessage_health::extend_doctor(daemon, Some(&live), &mut doctor);
    doctor
}

#[test]
fn a_delivered_a2a_receipt_survives_its_first_failed_write_and_doctor_is_healthy() {
    let clock = Arc::new(ouro_core::ManualClock::new(1_700_000_000_000));
    let mut world = World::in_dir_for_sense(tempfile::tempdir().unwrap(), clock.clone(), "a2a");
    world.plugin.take().unwrap().shutdown();
    let host = world.daemon.sense_host().unwrap();
    let (_, token) = ensure_sense_token(&world.root, "a2a").unwrap();
    let handler = Arc::new(ReceiptWriteLock {
        db: ouro_arc::bundle_db_path(&world.root),
        outbox: world.outbox.clone(),
        release: Mutex::default(),
    });
    world.plugin = Some(connect(&host, "a2a", &token, handler.clone()));
    assert!(host.wait_idle(WAIT));
    world.send_message_via("cli:receipt", "a2a", PEER, "The synthetic parcel arrived.");
    // The synthetic model clips its reply; inspect the complete tool result it received.
    let result: Value = world
        .model
        .requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .messages
        .iter()
        .rev()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ouro_core::ContentBlock::ToolResult {
                content,
                is_error: false,
                ..
            } => Some(serde_json::from_str(content).unwrap()),
            _ => None,
        })
        .unwrap();
    handler
        .release
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(result["delivered"], true, "{result}");
    assert_eq!(world.outbox.sent().len(), 1);
    let store = ouro_arc::ArcStore::open_bundle(&world.root).unwrap();
    let rows = store
        .list_side_effects(Some(ouro_arc::SideEffectStatus::Receipt))
        .unwrap();
    let delivered = rows.iter().find(|r| r.action == "sense.outbound").unwrap();
    assert_eq!(delivered.attempts, 1);
    assert_eq!(
        delivered.receipt.as_ref().unwrap(),
        &json!({"external_message_id": "imsg-1", "delivered_at": 1_000, "other_message_ids": ["a2a-part-2"]})
    );
    assert!(!store.has_saved_receipt(&delivered.idempotency_key).unwrap());
    clock.advance(10 * 60_000);
    host.sweep_stuck_outbound();
    let doctor = receipt_doctor(&world.daemon);
    assert_eq!(doctor["ok"], true, "{doctor}");
    assert_eq!(
        doctor["self_healing"]["unresolved_outbound_sends"]["stuck"],
        0
    );
    assert_eq!(world.outbox.sent().len(), 1);
    eprintln!(
        "receipt acceptance: sends=1, attempts=1, exact receipt saved, doctor={}",
        doctor["ok"]
    );
}

#[test]
fn a_lasting_receipt_failure_never_resends_and_restart_saves_the_original_evidence() {
    let clock = Arc::new(ouro_core::ManualClock::new(1_700_000_000_000));
    let mut world = World::in_dir_for_sense(tempfile::tempdir().unwrap(), clock.clone(), "a2a");
    let host = world.daemon.sense_host().unwrap();
    assert!(host.wait_idle(WAIT));
    let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(&world.root)).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_receipt BEFORE UPDATE ON side_effect_journal
         WHEN NEW.status = 'receipt' BEGIN SELECT RAISE(ABORT, 'receipt store unavailable'); END;",
    )
    .unwrap();
    let key = "receipt:known-delivered";
    assert_eq!(
        host.send_proactive("a2a", PEER, "Synthetic delivery.", key)
            .unwrap(),
        "imsg-1"
    );
    let store = ouro_arc::ArcStore::open_bundle(&world.root).unwrap();
    assert!(store.has_saved_receipt(key).unwrap());
    store
        .begin_side_effect(
            &ouro_arc::SideEffectAttempt {
                idempotency_key: "receipt:genuinely-stuck",
                action: "sense.outbound",
                digest: "unknown",
                supports_idempotency: false,
                can_reconcile: false,
            },
            clock.now_ms(),
        )
        .unwrap();
    clock.advance(10 * 60_000);
    for _ in 0..3 {
        host.sweep_stuck_outbound();
    }
    let doctor = receipt_doctor(&world.daemon);
    assert_eq!(
        doctor["self_healing"]["unresolved_outbound_sends"]["stuck"], 2,
        "{doctor}"
    );
    assert_eq!(world.outbox.sent().len(), 1);
    assert!(
        host.send_proactive("a2a", PEER, "Synthetic delivery.", key)
            .is_err()
    );
    world.plugin.take().unwrap().shutdown();
    host.shutdown();
    // A new host on the same store restores receipts before it accepts a sense.
    world.daemon.detach_sense_host();
    let restarted = Arc::new(Daemon::open(&world.root).unwrap().with_clock(clock.clone()));
    let next = build_sense_host(
        restarted.clone(),
        world.model.clone(),
        LaneName::Outward,
        vec![],
    )
    .unwrap();
    restarted.attach_sense_host(next.clone());
    let (_, token) = ensure_sense_token(&world.root, "a2a").unwrap();
    let plugin = connect(&next, "a2a", &token, world.outbox.clone());
    assert!(next.wait_idle(WAIT));
    assert_eq!(world.outbox.sent().len(), 1);
    assert!(store.has_saved_receipt(key).unwrap());
    db.execute_batch("DROP TRIGGER fail_receipt").unwrap();
    next.sweep_stuck_outbound();
    let row = store.get_side_effect(key).unwrap().unwrap();
    assert_eq!(row.status, ouro_arc::SideEffectStatus::Receipt);
    assert_eq!(row.receipt.unwrap()["external_message_id"], "imsg-1");
    assert_eq!(row.attempts, 1);
    assert!(!store.has_saved_receipt(key).unwrap());
    assert_eq!(
        next.send_proactive("a2a", PEER, "Synthetic delivery.", key)
            .unwrap(),
        "imsg-1"
    );
    assert_eq!(world.outbox.sent().len(), 1);
    let unknown = store
        .get_side_effect("receipt:genuinely-stuck")
        .unwrap()
        .unwrap();
    assert!(unknown.receipt.is_none());
    eprintln!(
        "lasting receipt acceptance: sends=1 through sweeps/reconnect/restart; original evidence recovered; unknown send retained"
    );
    plugin.shutdown();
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
        let recorder = world.daemon.outbound_recorder("send_message");
        let from = Some("cli:dispatch");
        recorder
            .send(&host, "imessage", "bridge", line, "bridge-1", from)
            .unwrap();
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
    let receipt = world.send_message("imessage:chat-1#trip", "chat-1", text);
    assert_eq!(receipt["delivered"], true);
    assert_eq!(receipt["message_id"], "imsg-1");
    assert_eq!(receipt["session"], "imessage:chat-1");
    assert!(receipt.get("session_record").is_none(), "{receipt}");
    assert_eq!(world.outbox.sent(), vec![("chat-1".into(), text.into())]);

    let record = sent_by("imessage:chat-1#trip", text);
    let reply = world.inbound("chat-1", "Thanks! Which desk?");
    assert!(reply.contains("Which desk?"), "{reply}");
    assert_seen_before(
        &world.model.shown_with("Thanks! Which desk?"),
        &record,
        "Thanks! Which desk?",
    );
    assert_eq!(world.records("imessage:chat-1"), vec![record]);
    assert!(world.records("imessage:chat-1#trip").is_empty());
}

/// A text to the wrong chat is seen at once, and a turn below Family isn't told who is in it.
#[test]
fn a_send_names_who_is_in_the_chat_it_went_to() {
    let world = World::new();
    let shared = "+15550100009";
    for (id, admission, account) in [
        ("robin", "active", "+15550100003"),
        ("lee", "unverified", "+15550100004"),
        ("one", "active", shared),
        ("two", "active", shared),
    ] {
        let friend = json!({
            "id": id, "name": id, "trustLevel": "friend", "admissionState": admission,
            "externalIds": [{"provider": "imessage", "externalId": account}],
        });
        write_file(
            &world.root,
            &format!("friends/{id}.json"),
            &friend.to_string(),
        );
    }
    let accounts = ["+15550100003", "+15550100004", "+15550100005", shared];
    let there = accounts.map(|account| json!({"account": account}));
    *world.outbox.people.lock().unwrap() = Some(json!(there));
    let named = json!([
        "robin (friend_id: robin)",
        "+15550100004",
        "+15550100005",
        shared
    ]);
    let receipt = world.send_message("cli:owner", "trip", "Tickets are booked.");
    assert_eq!(receipt["people"], named, "{receipt}");

    world.deliver_from(FAMILY_PHONE, "trip", &format!("Wait {HOLD}"));
    world.model.wait_until_held();
    let handed = world.send_message_text("cli:owner", "trip", "The train is at noon.");
    assert!(handed.contains(r#""handed":true"#), "{handed}");
    assert!(handed.contains(&format!(r#""people":{named}"#)), "{handed}");
    world.model.release();
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));

    let call = json!({"sense": "imessage", "conversation_id": "other", "text": "Hello."});
    let mut req = TurnRequest::new("cli:friend", &format!("/tool send_message {call}"));
    req.trust = Trust::Friend;
    let executor: Arc<dyn ModelExecutor> = world.model.clone();
    let text = world.daemon.run_turn_arc(&req, executor).unwrap().text;
    assert!(text.contains(r#""handed":true"#), "{text}");
    assert!(
        !text.contains("people") && !text.contains("+1555"),
        "{text}"
    );

    *world.outbox.people.lock().unwrap() = None;
    let receipt = world.send_message("cli:owner", "trip", "See you there.");
    assert_eq!(receipt["handed"], true);
    assert!(receipt.get("people").is_none(), "{receipt}");
}

/// An agent that knows the chat only by its session id (from peek_session or a friend's handle)
/// reaches the same conversation as one that passes the bare id.
#[test]
fn a_send_message_to_a_session_id_reaches_that_sessions_conversation() {
    let world = World::new();
    let text = "Same chat, named by its session.";
    let receipt = world.send_message("imessage:chat-1#trip", "imessage:chat-1", text);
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
    let receipt = world.send_message_text(
        "imessage:chat-9#trip",
        "chat-9",
        "The keys are under the mat.",
    );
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
fn busy_peer_send_message_reports_waiting_and_only_records_a_real_receipt() {
    use ouro_daemon::nerves::sense_checks::check_senses;
    use ouro_sense_sdk::code;
    use std::sync::atomic::AtomicBool;

    #[derive(Default)]
    struct Peer {
        ready: AtomicBool,
        messages: Outbox,
    }
    impl SenseHandler for Peer {
        fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            if !self.ready.load(Ordering::SeqCst) {
                return Err(RpcError {
                    code: code::RETRYABLE,
                    message: "peer is busy".into(),
                    data: Some(
                        json!({"verdict":"refused","peer_code":code::BACKPRESSURE,"whole_message":true}),
                    ),
                });
            }
            self.messages.outbound(p)
        }
    }

    let world = World::new();
    let host = world.daemon.sense_host().unwrap();
    let (_, token) = ensure_sense_token(&world.root, "a2a").unwrap();
    let peer = Arc::new(Peer::default());
    let plugin = connect(&host, "a2a", &token, peer.clone());
    let call = json!({"sense":"a2a", "conversation_id": PEER, "text":"synthetic note"});
    let mut req = TurnRequest::new("cli:owner", &format!("/tool send_message {call}"));
    req.trust = Trust::Family;
    req.inbound_key = Some("synthetic-turn".into());
    let report = world
        .daemon
        .run_turn_arc(&req, world.model.clone())
        .unwrap();
    let text = report
        .text
        .strip_prefix("synthetic: tool result: ")
        .unwrap();
    let answer: Value = serde_json::from_str(text).unwrap_or_else(|_| panic!("{text}"));
    assert_eq!(answer["delivered"], false);
    assert_eq!(answer["queued"], true);
    assert!(answer["retry_until"].is_string() && answer.get("message_id").is_none());
    assert!(peer.messages.sent().is_empty());
    let waits = host.store().peer_waits().unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].from_session.as_deref(), Some("cli:owner"));
    let doctor = || {
        let live = json!({"senses": world.daemon.senses_snapshot(Some(&host))});
        check_senses(&world.daemon, Some(&live))
            .into_iter()
            .find(|v| v.sense == "a2a")
            .unwrap()
    };
    let v = doctor();
    assert!(
        v.ok() && v.says.contains("busy") && v.says.contains("Biscuit"),
        "{v:?}"
    );
    assert!(!v.says.contains("synthetic note"));
    plugin.shutdown();
    host.shutdown();
    peer.ready.store(true, Ordering::SeqCst);
    let host = build_sense_host(
        world.daemon.clone(),
        world.model.clone(),
        LaneName::Outward,
        vec![],
    )
    .unwrap();
    world.daemon.attach_sense_host(host.clone());
    let plugin = connect(&host, "a2a", &token, peer.clone());
    let delivered = peer.messages.wait_for(1);
    assert_eq!(delivered.len(), 1);
    assert!(!delivered[0].1.contains("cli:owner"));
    host.shutdown();
    let records = world.records(&format!("a2a:{PEER}"));
    assert_eq!(records.len(), 1);
    let (header, text) = records[0].split_once("] ").unwrap();
    assert_eq!(text, "synthetic note");
    if header != "[you sent this via send_message" {
        let at = header
            .strip_prefix("[you sent this to this chat via send_message from cli:owner at ")
            .unwrap();
        assert!(ouro_arc::parse_iso8601_utc_ms(at).is_ok());
    }
    assert!(host.busy_peers().unwrap().is_empty());
    plugin.shutdown();
}

#[derive(Default)]
struct Busy(Mutex<Vec<String>>);

impl SenseHandler for Busy {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.0.lock().unwrap().push(p.idempotency_key.clone());
        if p.idempotency_key.starts_with("out:") {
            return Ok(DeliveryReceipt {
                external_message_id: "second".into(),
                delivered_at: 1,
                other_message_ids: vec![],
            });
        }
        Err(RpcError {
            code: ouro_sense_sdk::code::RETRYABLE,
            message: "busy".into(),
            data: Some(json!({"verdict":"refused","peer_code":-32012,"whole_message":true})),
        })
    }
}

fn peer_inbound(key: &str, text: &str) -> InboundParams {
    InboundParams {
        idempotency_key: key.into(),
        transport: "a2a".into(),
        conversation_id: PEER.into(),
        thread_id: None,
        sender_external_id: PEER.into(),
        sent_at: 0,
        content_blocks: vec![ContentBlock::Text { text: text.into() }],
        attachments: vec![],
        transport_meta: json!({"peer":true}),
    }
}

#[test]
fn busy_review_queued_same_chat_tool_owns_the_answer_not_a_second_final() {
    let world = World::new();
    let host = world.daemon.sense_host().unwrap();
    let (_, token) = ensure_sense_token(&world.root, "a2a").unwrap();
    let peer = Arc::new(Busy::default());
    let plugin = connect(&host, "a2a", &token, peer.clone());
    plugin
        .send_inbound(&peer_inbound("request", UPDATE))
        .unwrap();
    assert!(host.wait_idle(WAIT));
    let keys = peer.0.lock().unwrap().clone();
    assert_eq!(
        host.store()
            .peer_submission("a2a:a2a:request", Some("did:key:other"), &[])
            .unwrap(),
        None
    );
    assert_eq!(
        host.store()
            .peer_submission("a2a:a2a:other", Some(PEER), &[])
            .unwrap(),
        None
    );
    plugin.shutdown();
    host.shutdown();
    assert!(keys[0].starts_with("tool:send_message:"), "{keys:?}");
    assert!(keys.iter().all(|k| k == &keys[0]), "{keys:?}");
}

#[test]
fn busy_review_confirmed_tool_answer_covers_joined_rows_after_restart() {
    let world = World::new();
    let host = world.daemon.sense_host().unwrap();
    let (_, token) = ensure_sense_token(&world.root, "a2a").unwrap();
    let peer = Arc::new(Outbox::default());
    let plugin = connect(&host, "a2a", &token, peer.clone());
    // Interrupt settlement of a real, already read member, not one added after the send.
    let member = "a2a:a2a:joined";
    let db = rusqlite::Connection::open(host.store().path()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER interrupt_member BEFORE UPDATE OF status ON turn_attempts
         WHEN NEW.inbound_key = 'a2a:a2a:joined' AND NEW.status = 'completed'
           AND NOT EXISTS (SELECT 1 FROM control_flags WHERE name = 'synthetic:reopened')
         BEGIN SELECT RAISE(ABORT, 'synthetic stop before member settlement'); END;",
    )
    .unwrap();
    plugin
        .send_inbound(&peer_inbound(
            "request",
            &format!("{HOLD} {UPDATE} [read joined]"),
        ))
        .unwrap();
    world.model.wait_until_held();
    plugin
        .send_inbound(&peer_inbound("joined", "also check Friday"))
        .unwrap();
    world.model.release();
    assert!(host.wait_idle(WAIT));
    assert_eq!(peer.sent().len(), 1);
    assert!(peer.sent()[0].1.starts_with(UPDATE_TEXT));
    plugin.shutdown();
    host.shutdown();
    assert_eq!(
        host.store().turn_attempt(member).unwrap().unwrap().status,
        ouro_arc::TurnStatus::Pending
    );
    assert_eq!(
        host.store().joined_turn(member).unwrap().as_deref(),
        Some("a2a:a2a:request")
    );
    assert_eq!(
        host.store().peer_submission(member, None, &[]).unwrap(),
        Some(ouro_arc::SideEffectStatus::Receipt)
    );
    host.store()
        .set_flag("synthetic:reopened", true, 1_000)
        .unwrap();
    let restarted = build_sense_host(
        world.daemon.clone(),
        world.model.clone(),
        LaneName::Outward,
        vec![],
    )
    .unwrap();
    world.daemon.attach_sense_host(restarted.clone());
    let plugin = connect(&restarted, "a2a", &token, peer.clone());
    assert!(restarted.wait_idle(WAIT));
    plugin.shutdown();
    restarted.shutdown();
    assert_eq!(peer.sent().len(), 1, "the answered member ran again");
    assert_eq!(
        restarted
            .store()
            .turn_attempt(member)
            .unwrap()
            .unwrap()
            .attempts,
        0
    );
}

/// A turn that sends its peer a note, reads their next question, and does what `then` says. One
/// that answers in its last words has its note sent by the test: after a `send_message` that says
/// it was delivered, the runner never offers those words.
/// The question, in a turn of its own, is answered with [`OWN_ANSWER`].
struct NoteThenReads {
    then: Then,
    calls: AtomicUsize,
    noted: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    asked: Mutex<std::sync::mpsc::Receiver<()>>,
}

enum Then {
    SendsFile { path: PathBuf, words: &'static str },
    Answers,
}

const ASKS: &str = "and what about Friday?";
const OWN_ANSWER: &str = "Friday is free.";
const LAST_WORDS: &str = "All done, and Friday is free.";

impl ModelExecutor for NoteThenReads {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        use ouro_core::{ContentBlock as Block, ModelEvent, StopReason};
        let last = request.messages.last().unwrap();
        let tool = |id: &str, mut call: Value| {
            call["sense"] = json!("a2a");
            call["conversation_id"] = json!(PEER);
            vec![
                ModelEvent::Block(Block::tool_use(id, "send_message", call)),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        };
        let says = |text: &str| {
            vec![
                ModelEvent::TextDelta(text.into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        };
        let events = if last.text().contains(ASKS) {
            says(OWN_ANSWER)
        } else {
            match (self.calls.fetch_add(1, Ordering::SeqCst), &self.then) {
                (0, Then::SendsFile { .. }) => tool("note", json!({"text": UPDATE_TEXT})),
                (0 | 1, then) if self.noted.lock().unwrap().is_some() => {
                    drop(self.noted.lock().unwrap().take());
                    self.asked.lock().unwrap().recv_timeout(WAIT).unwrap();
                    let read = cancel.take_steering();
                    assert!(read.iter().any(|text| text.contains(ASKS)), "{read:?}");
                    match then {
                        Then::SendsFile { path, words } => {
                            tool("file", json!({"text": words, "attachments": [path]}))
                        }
                        Then::Answers => says(LAST_WORDS),
                    }
                }
                _ => says(LAST_WORDS),
            }
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// Runs [`NoteThenReads`] against a peer, with `meddle` run once the question is in, and returns
/// the first line of each message the peer got and how the question's own row ended.
fn note_then_reads(
    then: impl FnOnce(&Path) -> Then,
    meddle: impl FnOnce(&rusqlite::Connection),
) -> (Vec<String>, ouro_arc::TurnAttempt) {
    let world = World::new();
    let (noted, note_went) = std::sync::mpsc::channel();
    let (ask, asked) = std::sync::mpsc::channel();
    let then = then(&world.root);
    let answers = matches!(then, Then::Answers);
    let model = Arc::new(NoteThenReads {
        then,
        calls: AtomicUsize::new(0),
        noted: Mutex::new(Some(noted)),
        asked: Mutex::new(asked),
    });
    let host = build_sense_host(world.daemon.clone(), model, LaneName::Outward, vec![]).unwrap();
    world.daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(&world.root, "a2a").unwrap();
    let peer = Arc::new(Outbox::default());
    let plugin = connect(&host, "a2a", &token, peer.clone());
    plugin
        .send_inbound(&peer_inbound("reader", "Plan the week."))
        .unwrap();
    // The model lets go of its end when the note is next to go, or has gone.
    assert_eq!(
        note_went.recv_timeout(WAIT),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    );
    if answers {
        let sender = ouro_sense_host::host::PeerSender {
            session: "a2a:synthetic",
            turn: Some("a2a:a2a:reader"),
        };
        let key = "tool:send_message:note";
        host.send_peer_message(PEER, None, UPDATE_TEXT, key, Some(sender))
            .unwrap();
    }
    plugin.send_inbound(&peer_inbound("late", ASKS)).unwrap();
    meddle(&rusqlite::Connection::open(host.store().path()).unwrap());
    ask.send(()).unwrap();
    assert!(host.wait_idle(WAIT));
    // What waits goes on when the peer's sense is back, and nothing that ended goes again.
    plugin.shutdown();
    let plugin = connect(&host, "a2a", &token, peer.clone());
    assert!(host.wait_idle(WAIT));
    plugin.shutdown();
    host.shutdown();
    let sent = peer.sent();
    let first_line = |(_, text): &(String, String)| text.lines().next().unwrap_or("").into();
    let reader = host.store().turn_attempt("a2a:a2a:reader").unwrap();
    assert_eq!(reader.unwrap().status, ouro_arc::TurnStatus::Completed);
    let late = host.store().turn_attempt("a2a:a2a:late").unwrap();
    (sent.iter().map(first_line).collect(), late.unwrap())
}

#[test]
fn a_question_answered_with_a_file_is_not_answered_again() {
    for words in ["Here is the plan, Friday included.", ""] {
        let file = |root: &Path| {
            let path = root.join("plan.txt");
            std::fs::write(&path, "the plan").unwrap();
            Then::SendsFile { path, words }
        };
        let (sent, late) = note_then_reads(file, |_| ());
        assert_eq!(sent, [UPDATE_TEXT, words]);
        assert_eq!(late.status, ouro_arc::TurnStatus::Completed);
        assert_eq!(late.attempts, 0, "it ran by itself too");
    }
}

/// Whether an earlier send stands in for the answer can't be read, so the refusal is said.
#[test]
fn a_refused_turn_is_told_of_though_its_sends_cannot_be_read() {
    let world = World::new();
    let (ready, started) = std::sync::mpsc::channel();
    let (go, held) = std::sync::mpsc::channel::<()>();
    let gate = Mutex::new((ready, held));
    let model = Arc::new(ouro_mind::testing::ScriptedModel::new(Box::new(
        move |_, _| {
            let gate = gate.lock().unwrap();
            gate.0.send(()).unwrap();
            gate.1.recv_timeout(WAIT).unwrap();
            Err(ModelError::Refused("refusal".into()))
        },
    )));
    let host = build_sense_host(world.daemon.clone(), model, LaneName::Outward, vec![]).unwrap();
    world.daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(&world.root, "a2a").unwrap();
    let peer = Arc::new(Outbox::default());
    let plugin = connect(&host, "a2a", &token, peer.clone());
    plugin
        .send_inbound(&peer_inbound("reader", "Plan the week."))
        .unwrap();
    started.recv_timeout(WAIT).unwrap();
    let sender = ouro_sense_host::host::PeerSender {
        session: "a2a:synthetic",
        turn: Some("a2a:a2a:reader"),
    };
    host.send_peer_message(PEER, None, "on it", "note", Some(sender))
        .unwrap();
    rusqlite::Connection::open(host.store().path())
        .unwrap()
        .execute_batch(
            "PRAGMA ignore_check_constraints = ON;
             UPDATE side_effect_journal SET status = 'unreadable' WHERE idempotency_key = 'note';",
        )
        .unwrap();
    go.send(()).unwrap();
    assert!(host.wait_idle(WAIT));
    plugin.shutdown();
    host.shutdown();
    let said: Vec<_> = peer.sent().into_iter().map(|(_, text)| text).collect();
    assert_eq!(said, ["on it", ouro_sense_host::runner::REFUSAL_REPLY]);
}

/// What became of the note can change, or fail to be read, as the turn that sent it ends. The
/// question it never covered is answered once whatever is read when.
#[test]
fn a_note_whose_fate_changes_as_the_turn_ends_neither_loses_nor_repeats_an_answer() {
    for (at_first, then, expected) in [
        ("unreadable", "receipt", LAST_WORDS),
        ("unknown", "receipt", LAST_WORDS),
        ("attempted", "unknown", OWN_ANSWER),
    ] {
        // The turn settles what it read between the two moments its own answer is decided at.
        let meddle = |db: &rusqlite::Connection| {
            db.execute_batch(&format!(
                "PRAGMA ignore_check_constraints = ON;
                 UPDATE side_effect_journal SET status = '{at_first}'
                   WHERE idempotency_key LIKE 'tool:send_message:%';
                 CREATE TRIGGER settled AFTER UPDATE ON control_flags
                   WHEN NEW.name LIKE 'joined:a2a:a2a:late%'
                 BEGIN UPDATE side_effect_journal SET status = '{then}'
                   WHERE idempotency_key LIKE 'tool:send_message:%'; END;
                 CREATE TRIGGER parted AFTER DELETE ON control_flags
                   WHEN OLD.name LIKE 'joined:a2a:a2a:late%'
                 BEGIN UPDATE side_effect_journal SET status = '{then}'
                   WHERE idempotency_key LIKE 'tool:send_message:%'; END;"
            ))
            .unwrap();
        };
        let (sent, late) = note_then_reads(|_| Then::Answers, meddle);
        assert_eq!(sent, [UPDATE_TEXT, expected], "{at_first}, then {then}");
        assert_eq!(late.status, ouro_arc::TurnStatus::Completed, "{at_first}");
    }
}

/// A due reminder sends a busy peer one message. `meddle` runs before each step of its turn.
/// Returns the task and its newest receipt's outcome and summary.
fn reminder_to_a_busy_peer(
    meddle: impl Fn(&ouro_arc::ArcStore, usize) + Send + Sync + 'static,
) -> (ouro_arc::ScheduledTask, String, String) {
    use ouro_core::{ModelEvent, StopReason};
    use ouro_daemon::{BackgroundScheduler, SchedulerConfig};
    let world = World::new();
    let host = world.daemon.sense_host().unwrap();
    let (_, token) = ensure_sense_token(&world.root, "a2a").unwrap();
    let peer = Arc::new(Busy::default());
    let plugin = connect(&host, "a2a", &token, peer.clone());
    let mut task = host.store().wake_task(
        "peer-reminder".into(),
        "note".into(),
        "send a note".into(),
        "friend",
        1_000,
    );
    task.target_sense = Some("a2a".into());
    task.target_conversation_id = Some(PEER.into());
    host.store().create_scheduled_task(&task).unwrap();
    let daemon = world.daemon.clone();
    let model = Arc::new(ouro_mind::testing::ScriptedModel::new(Box::new(
        move |_, step| {
            meddle(&daemon.arc_store().unwrap(), step);
            Ok(if step == 0 {
                vec![
                    ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                        "call",
                        "send_message",
                        json!({"sense":"a2a","conversation_id":PEER,"text":"a reminder"}),
                    )),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]
            } else {
                vec![
                    ModelEvent::TextDelta("waiting".into()),
                    ModelEvent::Stop(StopReason::EndTurn),
                ]
            })
        },
    )));
    let scheduler =
        BackgroundScheduler::new(world.daemon.clone(), model, SchedulerConfig::default());
    let report = scheduler.tick();
    let state = host
        .store()
        .get_scheduled_task(&task.id)
        .unwrap()
        .unwrap()
        .body;
    let receipts = host.store().list_habit_receipts(Some(&task.id)).unwrap();
    plugin.shutdown();
    host.shutdown();
    assert!(!peer.0.lock().unwrap().is_empty(), "{report:?}");
    (
        state,
        receipts[0].outcome.clone(),
        receipts[0].summary.clone(),
    )
}

#[test]
fn busy_review_queued_reminder_does_not_book_a_second_send() {
    let (task, outcome, _) = reminder_to_a_busy_peer(|_, _| {});
    assert!(!task.enabled && task.next_run_ms.is_none(), "{task:?}");
    assert_eq!(outcome, "queued");
}

#[test]
fn a_reminder_whose_message_may_have_arrived_sends_no_other() {
    let (task, outcome, summary) = reminder_to_a_busy_peer(|store, step| {
        if step == 1 {
            let wait = store.peer_waits().unwrap().remove(0);
            store.quarantine_side_effect(&wait.key, 1_000).unwrap();
        }
    });
    assert!(!task.enabled && task.next_run_ms.is_none(), "{task:?}");
    assert_eq!(outcome, "undelivered");
    assert!(summary.starts_with("Not confirmed"), "{summary}");
}

#[test]
fn a_message_that_never_arrived_wakes_the_agent_once_with_its_text_and_a_way_to_act() {
    use ouro_daemon::{BackgroundScheduler, SchedulerConfig};
    let world = World::new();
    let host = world.daemon.sense_host().unwrap();
    let (_, token) = ensure_sense_token(&world.root, "a2a").unwrap();
    let peer = Arc::new(Busy::default());
    let plugin = connect(&host, "a2a", &token, peer.clone());
    let key = "synthetic-downgrade";
    host.send_peer_message(PEER, None, "private synthetic text", key, None)
        .unwrap();
    host.store()
        .quarantine_side_effect(key, world.daemon.clock().now_ms())
        .unwrap();
    host.sweep_stuck_outbound();
    let scheduler = BackgroundScheduler::new(
        world.daemon.clone(),
        world.model.clone(),
        SchedulerConfig::default(),
    );
    let report = scheduler.tick();
    assert_eq!(report.tasks_ran.len(), 1, "{report:?}");
    assert!(scheduler.tick().tasks_ran.is_empty());
    plugin.shutdown();
    host.shutdown();
    let requests = world.model.requests.lock().unwrap();
    let notice = requests
        .iter()
        .find(|req| {
            req.messages
                .iter()
                .any(|m| m.text().contains("private synthetic text"))
        })
        .unwrap();
    assert!(
        notice.tools.iter().any(|t| t.name == "send_message"),
        "the agent must be able to act on it: {:?}",
        notice.tools.iter().map(|t| &t.name).collect::<Vec<_>>()
    );
    assert_eq!(peer.0.lock().unwrap().len(), 1);
}

#[test]
fn busy_peer_control_api_returns_the_same_wait_not_a_delivery() {
    let world = World::new();
    let host = world.daemon.sense_host().unwrap();
    let (_, token) = ensure_sense_token(&world.root, "a2a").unwrap();
    let peer = Arc::new(Busy::default());
    let plugin = connect(&host, "a2a", &token, peer.clone());
    let server = ControlServer::start(
        world.daemon.clone(),
        world.model.clone(),
        Some(host.clone()),
        ControlConfig {
            bind_addr: "127.0.0.1:0".into(),
            write_descriptor: false,
            ..Default::default()
        },
    )
    .unwrap();
    let client = server.client();
    let key = "tool:send_message:cli:other:call:digest";
    let body = json!({"conversation_id":PEER, "text":"synthetic", "idempotency_key":key});
    let (status, pending) = client.post("/v1/senses/a2a/send", &body).unwrap();
    assert_eq!(status, 202);
    assert_eq!(pending["delivered"], false);
    assert_eq!(pending["queued"], true);
    assert_eq!(pending["idempotency_key"], key);
    assert_eq!(host.store().peer_waits().unwrap()[0].from_session, None);
    assert_eq!(client.send_sense_message("a2a", &body).unwrap(), pending);
    assert_eq!(peer.0.lock().unwrap().len(), 1);
    plugin.shutdown();
    host.shutdown();
}

#[test]
fn a_control_api_message_goes_in_its_chat_once_and_its_key_is_for_it_alone() {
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
    assert_eq!(first["handed"], true);
    assert!(first.get("delivered").is_none(), "{first}");
    let host = world.daemon.sense_host().unwrap();
    assert!(host.wait_idle(WAIT));
    let text = "Running ten minutes late.";
    let asked = || world.model.requests.lock().unwrap().len();
    assert_eq!((asked(), world.outbox.sent().len()), (1, 1));
    assert_ne!(world.outbox.sent()[0].1, text, "it went out as written");

    let retry = client.send_sense_message("imessage", &body).unwrap();
    assert_eq!(retry["handed"], true, "{retry}");
    // The same key for somebody else, or for other words, is another message.
    for (field, other) in [("conversation_id", "chat-3"), ("text", "Running early.")] {
        let mut changed = body.clone();
        changed[field] = json!(other);
        let (code, said) = client.post("/v1/senses/imessage/send", &changed).unwrap();
        assert_eq!(code, 502, "{said}");
        assert!(said.to_string().contains("conflicts"), "{said}");
    }
    assert!(host.wait_idle(WAIT));
    assert_eq!((asked(), world.outbox.sent().len()), (1, 1));
    assert!(world.records("imessage:chat-2").is_empty());
}

#[test]
fn a_send_that_waited_behind_a_held_conversation_lands_before_the_next_turn_there() {
    let (world, clock) = World::at_send_time();
    let lock = world.daemon.session_lock("imessage:chat-4");
    let busy = lock.lock().unwrap();
    let receipt = world.send_message(
        "imessage:chat-4#trip",
        "chat-4",
        "The plumber comes at noon.",
    );
    assert!(receipt.get("session_record").is_none(), "{receipt}");
    clock.advance(60_000);
    drop(busy);

    let record = sent_by("imessage:chat-4#trip", "The plumber comes at noon.");
    world.inbound("chat-4", "Noon works.");
    assert_seen_before(
        &world.model.shown_with("Noon works."),
        &record,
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
    for (id, text) in [("ask", "Book it."), ("decision", "approve")] {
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
    world.deliver_from(FAMILY_PHONE, "chat-10", "approve");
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
    send("decision", "approve");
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
    let first = world.send_message("imessage:chat-6#retry", "chat-6", "Dinner is at 7.");
    assert!(first.get("session_record").is_none(), "{first}");

    // The turn dies before saving its history; its call runs again with the same id and input.
    world.forget("imessage:chat-6#retry");
    let retry = world.send_message("imessage:chat-6#retry", "chat-6", "Dinner is at 7.");
    assert_eq!(retry["replayed"], true);
    assert_eq!(retry["message_id"], first["message_id"]);
    assert!(retry.get("session_record").is_none(), "{retry}");
    assert_eq!(world.outbox.sent().len(), 1);

    // A different message under a call id the provider reuses is still sent and recorded.
    world.forget("imessage:chat-6#retry");
    let other = world.send_message("imessage:chat-6#retry", "chat-6", "Make that 7:30.");
    assert!(other.get("replayed").is_none(), "{other}");
    assert!(other.get("session_record").is_none(), "{other}");
    assert_eq!(world.outbox.sent().len(), 2);
    assert_eq!(
        world.records("imessage:chat-6"),
        vec![
            sent_by("imessage:chat-6#retry", "Dinner is at 7."),
            sent_by("imessage:chat-6#retry", "Make that 7:30."),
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
    let first = world.send_message("imessage:chat-6#one", "chat-6", "Dinner is at 7.");
    let mut last = first["message_id"].as_str().unwrap().to_string();
    // A session that didn't send them is told before they go twice, and so is each other one.
    for (session, sent) in [("imessage:chat-6#two", 1), ("imessage:chat-6#three", 2)] {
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
    let told = world.send_message_text("imessage:chat-6#four", "chat-6", "Dinner is at 7.");
    assert!(told.contains(&last), "{told}");
    let other = world.send_message_text("imessage:chat-6#two", "chat-6", "Dinner is at 7.");
    assert!(other.contains(&last), "{other}");
    let sent = world.send_message("imessage:chat-6#two", "chat-6", "Dinner is at 7.");
    let newest = sent["message_id"].as_str().unwrap();
    let told = world.send_message_text("imessage:chat-6#four", "chat-6", "Dinner is at 7.");
    assert!(
        told.contains("not sent yet") && told.contains(newest),
        "{told}"
    );
}

#[test]
fn a_workers_message_to_a_quiet_chat_is_told_by_the_chats_own_turn() {
    let (world, _) = World::at_send_time();
    world.deliver_from(FAMILY_PHONE, "chat-9", "free for the npm sign-in?");
    world.outbox.wait_for(1);
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));

    let text = "Here's the sign-in link: https://x/1";
    let receipt = world.send_message("mcp:friend-ari:worker-1", "chat-9", text);
    assert_eq!(receipt["handed"], true, "{receipt}");
    assert!(receipt.get("message_id").is_none(), "{receipt}");
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));

    // They wrote nothing more, and were told once, in the chat's own words.
    let sent = world.outbox.sent();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[1].0, "chat-9");
    assert_ne!(sent[1].1, text, "it went out as written");
    assert!(world.records("imessage:chat-9").is_empty());
    let requests = world.model.requests.lock().unwrap();
    let brought = "brought here by your session mcp:friend-ari:worker-1";
    let read = requests.iter().filter(|r| {
        let last = r.messages.last().unwrap().text();
        last.contains(brought) && last.ends_with(text)
    });
    assert_eq!(read.count(), 1, "{requests:?}");
}

#[test]
fn a_note_for_a_quiet_chat_wakes_nobody_and_says_what_to_use_for_someone_waiting() {
    let (world, _) = World::at_send_time();
    world.deliver_from(FAMILY_PHONE, "chat-9", "free for the npm sign-in?");
    world.outbox.wait_for(1);
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    let before = world.history("imessage:chat-9");

    let note = json!({"session": "imessage:chat-9", "guidance": "the report is ready"});
    let left = read(&world, "mcp:friend-ari:worker-1", "steer_session", note);
    let seen = left["seen"].as_str().unwrap();
    assert!(
        seen.contains("started no turn") && seen.contains("`send_message`"),
        "{left}"
    );
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    assert_eq!(world.outbox.sent().len(), 1, "it was told without a turn");
    let after = world.history("imessage:chat-9");
    let answers = |h: &[(String, String)]| h.iter().filter(|(role, _)| role == "assistant").count();
    assert_eq!(answers(&after), answers(&before), "a turn ran: {after:?}");
}

#[test]
fn what_the_control_api_sends_someone_known_is_told_once_by_the_chats_own_turn() {
    let (world, _) = World::at_send_time();
    world.deliver_from(FAMILY_PHONE, "chat-9", "is the oven off?");
    world.outbox.wait_for(1);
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
    let text = "The oven is off.";
    let body = json!({"conversation_id": "chat-9", "text": text, "idempotency_key": "oven-1"});
    for _ in 0..2 {
        let said = server
            .client()
            .send_sense_message("imessage", &body)
            .unwrap();
        assert_eq!(said["ok"], true, "{said}");
        assert_eq!(said["handed"], true, "{said}");
        assert_eq!(said["idempotency_key"], "oven-1", "{said}");
        assert!(said.get("message_id").is_none(), "{said}");
        assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    }
    let sent = world.outbox.sent();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_ne!(sent[1].1, text, "it went out as written");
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
    for session in sessions {
        let text = format!("News from {session}");
        assert!(sent.iter().all(|(_, said)| *said != text), "{sent:?}");
    }
    let requests = world.model.requests.lock().unwrap();
    for session in sessions {
        let read = format!("brought here by your session {session}");
        assert!(
            requests
                .iter()
                .any(|r| serde_json::to_string(&r.messages).unwrap().contains(&read)),
            "the chat never read {session}'s"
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
    serde_json::from_str(ouro_core::outside::unmarked(text.unwrap())).unwrap()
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
    assert_eq!(sent.count(), 0, "it went out as written: {peek}");
}

#[test]
fn only_other_sessions_read_a_private_link_without_its_key() {
    // Made up: it opens nothing.
    const KEY: &str = "q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";
    let (world, _) = World::at_send_time();
    world.deliver_from(FAMILY_PHONE, "chat-16", "Where is the plan?");
    world.outbox.wait_for(1);
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    let text = format!("Here it is: https://plans.example/s/{KEY}/week");
    let shown = "Here it is: https://plans.example/s/[REDACTED:link-key]/week";
    world.send_message("imessage:chat-16", "chat-16", &text);

    // The person and the chat's own history have the working link.
    assert_eq!(world.outbox.sent()[1].1, text);
    let kept = world.history("imessage:chat-16");
    assert!(kept.iter().any(|(_, said)| said.contains(KEY)), "{kept:?}");

    let peek = read(
        &world,
        "cli:reader",
        "peek_session",
        json!({"session": "imessage:chat-16"}),
    );
    let entries = peek["newest_first"].as_array().unwrap();
    let sent = entries.iter().find(|e| e["kind"] == "sent").unwrap();
    assert_eq!(sent["text"], shown, "{peek}");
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
fn a_message_the_running_turn_never_read_gets_the_chats_next_turn_once() {
    let (world, _) = World::at_send_time();
    world.deliver_from(FAMILY_PHONE, "chat-13", &format!("{HOLD} yes"));
    world.model.wait_until_held();

    let other = "imessage:chat-6#retry";
    let text = "Build finished.";
    let receipt = world.send_message(other, "chat-13", text);
    assert_eq!(receipt["handed"], true, "{receipt}");
    // The call runs again with the same id and input.
    world.forget(other);
    let again = world.send_message(other, "chat-13", text);
    assert_eq!(again["handed"], true, "{again}");
    let asked = world.model.requests.lock().unwrap().len();

    // The turn was on its last step, so it ends without reading it, and the chat's next one does.
    world.model.release();
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    let sent = world.outbox.sent();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_ne!(sent[1].1, text, "it went out as written");
    assert!(world.records("imessage:chat-13").is_empty());
    let requests = world.model.requests.lock().unwrap();
    // Its second look comes first, and glimpses it.
    let turns = requests[asked..]
        .iter()
        .filter(|r| !crate::quiet_looks::holds_look(r));
    assert_eq!(turns.count(), 1);
    let read = requests.last().unwrap().messages.last().unwrap().text();
    assert!(read.ends_with(text), "{read}");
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
    let idle = world.send_message(
        "imessage:chat-11#worker",
        "chat-11",
        "Elsewhere: lunch at 1.",
    );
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
    assert_eq!(sent[1], ("chat-10".into(), UPDATE_TEXT.into()));
    assert!(sent.iter().all(|(_, text)| text != link), "{sent:?}");
    let guidance = "[brought here by your session mcp-v1:worker, for this chat.";
    step("checking the model requests");
    let requests = world.model.requests.lock().unwrap();
    let answering = requests
        .iter()
        .find(|r| {
            r.messages.last().is_some_and(|m| {
                m.content.iter().any(|b| {
                    matches!(b, ouro_core::ContentBlock::Text { text, .. }
                        if text.contains(guidance) && text.ends_with(link))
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
    // It wrote before it read the link, so its closing words about the link come back to it to
    // send.
    assert!(
        requests.iter().any(|r| {
            let shown = serde_json::to_string(&r.messages).unwrap();
            shown.contains(link) && shown.contains("[Not sent: you already wrote to this chat")
        }),
        "the turn never heard that its words about the link weren't sent: {requests:?}"
    );
    drop(requests);

    step("reading the chat histories");
    assert!(world.records("imessage:chat-10").is_empty());
    assert_eq!(
        world.records("imessage:chat-11"),
        vec![sent_by("imessage:chat-11#worker", "Elsewhere: lunch at 1.")]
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

/// The host tries a turn again on a new token. One whose answer was already saved sends that, and
/// says what the turn ran all the same.
#[test]
fn a_retry_that_finds_its_answer_saved_still_says_what_ran() {
    use ouro_sense_host::runner::{
        ReplyTo, TurnReply, TurnRequest as SenseTurnRequest, TurnRunner,
    };
    let dir = tempfile::tempdir().unwrap();
    let daemon = Arc::new(Daemon::open(bundle(dir.path())).unwrap());
    let runner = ouro_daemon::DaemonTurnRunner::new(
        Arc::clone(&daemon),
        Arc::new(SyntheticModel),
        LaneName::Outward,
    );
    let attempt = |attempt| {
        let said = runner.run(
            &SenseTurnRequest {
                session_id: format!("a2a:{PEER}"),
                text: r#"/tool read_file {"path": "psyche/SOUL.md"}"#.into(),
                sender: ouro_sense_host::identity::BoundSender {
                    transport: "a2a".into(),
                    external_id: PEER.into(),
                    friend_id: None,
                    display_name: None,
                    friend_trust: Trust::Friend,
                    ceiling: Trust::Friend,
                    effective: Trust::Friend,
                },
                attempt,
                cancel: CancelToken::new(),
                media: Vec::new(),
                group: None,
                reply_to: Some(ReplyTo {
                    sense: "a2a".into(),
                    conversation_id: PEER.into(),
                    message_id: None,
                    in_reply_to: None,
                }),
                clean_context: false,
                answers: Vec::new(),
                askers: Vec::new(),
                inbound_key: Some("a2a:twice".into()),
            },
            &mut |_| {},
        );
        let TurnReply::Text(said) = said else {
            panic!("no answer: {said:?}");
        };
        said
    };
    let first = attempt(1);
    let ran = "[harness: before this, its turn ran read_file]";
    assert!(first.ends_with(ran), "{first}");
    assert_eq!(attempt(2), first);

    // The same when another turn ran a tool in the chat before the attempt that answered.
    let store = daemon.arc_store().unwrap();
    let session = format!("a2a:{PEER}");
    let saved = store.session_history_blob(&session).unwrap().unwrap();
    let mut history: Vec<ouro_core::Message> = serde_json::from_str(&saved).unwrap();
    let answer = history.pop().unwrap();
    let again = history[0].clone();
    let mut other = again.clone();
    other.id = Some("turn:other".into());
    let shell = ouro_core::ContentBlock::tool_use("shell-1", "shell", json!({}));
    let done = ouro_core::ContentBlock::tool_result("shell-1", "done", false);
    history.extend([
        other,
        ouro_core::Message::assistant(vec![shell]),
        ouro_core::Message::user(vec![done]),
        ouro_core::Message::assistant_text("Done."),
        again,
        answer,
    ]);
    let generation = store.session_history_generation(&session).unwrap();
    let saved = serde_json::to_string(&history).unwrap();
    store
        .put_session_history_blob_cas_if_no_active_approval(&session, &saved, generation)
        .unwrap();
    assert_eq!(attempt(3), first);
}

/// Another turn can run in the chat between two attempts, and an approval can stop the second.
#[test]
fn a_retried_turn_says_what_all_its_attempts_ran_and_no_other_turn() {
    use ouro_core::{ContentBlock as Block, Message, ModelEvent, StopReason};
    for (books, ran) in [(false, "read_file"), (true, "read_file, book")] {
        let world = World::new();
        let host = world.daemon.sense_host().unwrap();
        let (_, token) = ensure_sense_token(&world.root, "a2a").unwrap();
        let outbox = Arc::new(Outbox::default());
        let _plugin = connect(&host, "a2a", &token, Arc::clone(&outbox));
        let opening = |key: &str| {
            let mut message = Message::user_text("Tell Biscuit.");
            message.id = Some(format!("turn:{key}"));
            message
        };
        let called = |id: &str, name: &str| {
            [
                Message::assistant(vec![Block::tool_use(id, name, json!({}))]),
                Message::user(vec![Block::tool_result(id, "done", false)]),
            ]
        };
        let mut history = vec![opening("cut-off")];
        history.extend(called("read-1", "read_file"));
        history.push(opening("other"));
        history.extend(called("shell-1", "shell"));
        history.push(Message::assistant_text("Done."));
        let store = world.daemon.arc_store().unwrap();
        let saved = serde_json::to_string(&history).unwrap();
        store
            .put_session_history_blob_cas_if_no_active_approval("cli:one", &saved, 0)
            .unwrap();

        let model: Arc<dyn ModelExecutor> = Arc::new(ouro_mind::testing::ScriptedModel::new(
            Box::new(move |_, step| {
                let (block, stop) = match step + usize::from(!books) {
                    0 => (
                        Block::tool_use("book-1", "book", json!({})),
                        StopReason::ToolUse,
                    ),
                    1 => {
                        let to =
                            json!({"sense": "a2a", "conversation_id": PEER, "text": "It's done."});
                        (
                            Block::tool_use("send-1", "send_message", to),
                            StopReason::ToolUse,
                        )
                    }
                    _ => (Block::text("Told."), StopReason::EndTurn),
                };
                Ok(vec![ModelEvent::Block(block), ModelEvent::Stop(stop)])
            }),
        ));
        let mut req = TurnRequest::new("cli:one", "Tell Biscuit.");
        req.trust = Trust::Family;
        req.inbound_key = Some("cut-off".into());
        let report = world.daemon.run_turn_arc(&req, Arc::clone(&model)).unwrap();
        if books {
            assert_eq!(report.status, "awaiting_approval");
            let asked = store.list_approvals(None).unwrap().remove(0);
            let answer = ouro_core::policy::ApprovalAnswer {
                checkpoint_id: asked.id,
                digest: asked.digest,
                approved: true,
                actor_trust: Trust::Family,
            };
            world
                .daemon
                .decide_approval_arc(&answer, None, LaneName::Outward, model)
                .unwrap();
        }
        let sent = outbox.wait_for(1)[0].1.clone();
        let mark = format!("[harness: before this, its turn ran {ran}]");
        assert!(sent.ends_with(&mark), "{sent}");
    }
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
/// answer as often as it is told to. The job `last` first cancels its own later runs, the job
/// `party` books with more words than one message shows, and `supper` reads the menu in the same
/// step.
struct Booker(Arc<AtomicUsize>);

impl ModelExecutor for Booker {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        use ouro_core::{ContentBlock as Block, ModelEvent, StopReason};
        if crate::boot::is_still_asked(request) {
            let goes = ModelEvent::Block(Block::text("RUN"));
            let events = [goes, ModelEvent::Stop(StopReason::EndTurn)];
            return Ok(Box::new(events.into_iter().map(Ok)));
        }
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
        let twice = (request.messages.iter()).any(|m| {
            ["Book twice", "Book two tables."]
                .iter()
                .any(|job| m.text().contains(job))
        });
        let came_of_it = results > usize::from(ends_itself || twice)
            || request
                .messages
                .last()
                .unwrap()
                .text()
                .contains("didn't run");
        let party = (request.messages.iter()).any(|m| m.text().contains("Book party"));
        let what = match party {
            true => json!({"for": "nine", "note": party_note()}),
            false => json!({"for": "two"}),
        };
        let refused = (request.messages.iter()).any(|m| m.text().contains("Book the refused"));
        if came_of_it && refused {
            self.0.fetch_add(1, Ordering::SeqCst);
            return Err(ModelError::Refused("cyber".into()));
        }
        let left = |n: usize| n.checked_sub(1);
        if came_of_it
            && self
                .0
                .try_update(Ordering::SeqCst, Ordering::SeqCst, left)
                .is_ok()
        {
            return Err(ModelError::Invalid("no answer today".into()));
        }
        let reads = (request.messages.iter()).any(|m| m.text().contains("Book supper"));
        if reads && results == 0 && !came_of_it {
            let events = [
                ModelEvent::Block(Block::tool_use("menu-1", "menu", json!({}))),
                ModelEvent::Block(Block::tool_use("book-1", "book", what)),
                ModelEvent::Stop(StopReason::ToolUse),
            ];
            return Ok(Box::new(events.into_iter().map(Ok)));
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
                    what,
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ],
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// The call that these parts of a request show, put together.
fn shown_in<'a>(parts: impl Iterator<Item = &'a String>) -> Value {
    let shown: String = parts
        .map(|m| m.split("```").nth(1).unwrap().trim_matches('\n'))
        .collect();
    serde_json::from_str(&shown).unwrap()
}

fn party_note() -> String {
    (0..600).map(|n| format!("guest{n} ")).collect()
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
    jobs_run_by(Arc::new(Booker(fails)), made_by, ids, world, clock)
}

/// [`jobs_made_in`], with `model` in place of [`Booker`].
fn jobs_run_by(
    model: Arc<dyn ModelExecutor>,
    made_by: &str,
    ids: &[&str],
    world: &World,
    clock: &Arc<ouro_core::ManualClock>,
) -> ouro_daemon::BackgroundScheduler {
    let chat = made_by.trim_end_matches("#side");
    if let Some(chat) = chat.strip_prefix("imessage:")
        && (world.daemon.sense_host().unwrap())
            .person_to_ask("imessage", chat, None)
            .is_none()
    {
        assert!(world.deliver_from(FAMILY_PHONE, chat, "hello"));
        world.only_what_comes_now();
    }
    let due = ouro_core::Clock::now_ms(clock.as_ref()) - 1_000;
    for id in ids {
        world.makes_job(id, made_by, due, None);
    }
    let scheduler = ouro_daemon::BackgroundScheduler::new(
        Arc::clone(&world.daemon),
        model,
        ouro_daemon::SchedulerConfig::default(),
    );
    scheduler.tick();
    world.idle();
    scheduler
}

impl World {
    /// Makes the job `id` in the session `made_by`, due at `due` and then `every` so often.
    fn makes_job(&self, id: &str, made_by: &str, due: u64, every: Option<&str>) {
        let once = ouro_arc::format_iso8601_utc(due);
        let task: ouro_arc::ScheduledTask = serde_json::from_value(json!({
            "id": id, "title": format!("Book {id}"), "prompt": TASK,
            "schedule": every.unwrap_or(&once), "next_run_ms": due,
            "enabled": true, "one_shot": every.is_none(), "status": "active", "trust": "family",
            "created_by_session": made_by, "created_at_ms": due,
        }))
        .unwrap();
        let store = self.daemon.arc_store().unwrap();
        store.create_scheduled_task(&task).unwrap();
    }

    /// `text` with the numbers the requests really have: 101 stands for the first's, 102 for the
    /// second's.
    fn numbered(&self, text: &str) -> String {
        let store = rusqlite::Connection::open(ouro_arc::bundle_db_path(&self.root)).unwrap();
        let sql = "SELECT json_extract(payload, '$.number') FROM side_effect_payloads \
                   WHERE idempotency_key GLOB 'decisions:ask:*' ORDER BY rowid";
        let mut asks = store.prepare(sql).unwrap();
        let numbers = asks.query_map([], |r| r.get::<_, u64>(0)).unwrap();
        (101..)
            .zip(numbers)
            .fold(text.into(), |text: String, (stands, number)| {
                text.replace(&format!("{stands}"), &number.unwrap().to_string())
            })
    }

    fn idle(&self) {
        assert!(self.daemon.sense_host().unwrap().wait_idle(WAIT));
    }

    /// Forgets what was sent so far, once every turn has ended.
    fn only_what_comes_now(&self) {
        self.idle();
        self.outbox.sent.lock().unwrap().clear();
    }

    /// Ari writes `text`, and the turn that answers it ends. Returns what the model was shown.
    fn ari_says(&self, text: &str) -> String {
        self.says(FAMILY_PHONE, text)
    }

    /// [`Self::ari_says`], from whoever has `phone`.
    fn says(&self, phone: &str, text: &str) -> String {
        let text = &self.numbered(text);
        let before = self.outbox.sent().len();
        assert!(self.deliver_from(phone, "ari", text));
        self.outbox.wait_for(before + 1);
        assert!(self.daemon.sense_host().unwrap().wait_idle(WAIT));
        // Ahead of what the chat's turn reads next, such as how long they have waited.
        let requests = self.model.requests.lock().unwrap();
        let mut shown = requests.iter().rev().map(|r| r.messages.last().unwrap());
        (shown.find(|m| m.role == Role::User && m.text().contains(text.as_str())))
            .map_or(String::new(), |m| m.text())
    }

    /// Goes on with the jobs that can, on the model whose requests are kept.
    fn goes_on(&self) {
        let (daemon, model) = (Arc::clone(&self.daemon), self.model.clone());
        ouro_daemon::BackgroundScheduler::new(daemon, model, Default::default()).tick();
    }

    fn job_said(&self, id: &str) -> String {
        let history = self.history(&format!("scheduled:{id}"));
        history.into_iter().map(|(_, text)| text + "\n").collect()
    }

    /// How often the call the job `id` asked about ran.
    fn ran(&self, id: &str) -> usize {
        let store = self.daemon.arc_store().unwrap();
        let kept = store.session_history_blob(&format!("scheduled:{id}"));
        kept.unwrap().unwrap().matches("\"booked\"").count()
    }

    fn in_store(&self, sql: &str) {
        let store = rusqlite::Connection::open(ouro_arc::bundle_db_path(&self.root)).unwrap();
        store.execute_batch(sql).unwrap();
    }

    /// Leaves the request, or its `part` such as `:1`, as a send that came to `status`.
    fn request_is(&self, status: &str, part: &str) {
        let at = self
            .daemon
            .arc_store()
            .unwrap()
            .list_approvals(None)
            .unwrap();
        self.in_store(&format!(
            "UPDATE side_effect_journal SET status = '{status}', receipt = NULL \
             WHERE idempotency_key = 'ask:{}{part}'",
            at[0].id
        ));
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
        assert!(asked.contains(&world.numbered(part)), "{part} in {asked}");
    }
    // Looking again asks nothing twice.
    scheduler.tick();
    assert_eq!(world.outbox.sent().len(), 1);

    let shown = world.ari_says("approve");
    assert!(
        shown.contains("[This approved the request (Run `book`)."),
        "{shown}"
    );
    assert_eq!(world.waiting(), 1, "the chat's turn ran nothing");
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
    assert!(world.job_said("dinner").contains("Done with the table."));
    assert!(!world.job_said("dinner").contains("denied"));
}

/// Whoever gave the answer hears once, in that chat, that the job stopped, and whether the call ran:
/// after a yes, a no and a yes its job could only use once the request had run out.
#[test]
fn a_job_refused_after_its_answer_is_told_of_where_it_was_answered() {
    let ran = "Finished in that turn: `book` (1)";
    let none = "no finished step";
    for (answer, late, did) in [
        ("approve", false, ran),
        ("deny", false, none),
        ("approve", true, ran),
    ] {
        let (world, clock, scheduler) = waiting_jobs(&["the refused table"]);
        world.ari_says(answer);
        for hour in [u64::from(late), 1, 1, 1] {
            clock.advance(hour * 60 * 60 * 1000);
            scheduler.tick();
            assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
        }
        let requests = world.model.requests.lock().unwrap();
        let news: Vec<_> = (requests.iter().filter_map(|r| r.messages.last()))
            .map(ouro_core::Message::text)
            .filter(|text| text.contains("Then a turn of it was refused"))
            .collect();
        assert_eq!(news.len(), 1, "{answer}: {news:?}");
        let request = world.numbered("(request 101)");
        for part in [&*request, "its category `cyber`", did] {
            assert!(
                news[0].contains(part),
                "{answer} {late}, {part}: {}",
                news[0]
            );
        }
        assert!(!news[0].contains("Book"), "{}", news[0]);
        let store = world.daemon.arc_store().unwrap();
        let tasks = store.list_scheduled_tasks().unwrap();
        assert_eq!(tasks.len(), 1, "one turn tells them, not two: {tasks:?}");
    }
}

/// The number that answers one request never reaches the model, and isn't talk about the other.
#[test]
fn two_requests_of_the_chats_own_are_each_answered_by_a_bare_number() {
    let world = World::new();
    let idle = || assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    for party in ["two", "six"] {
        let asks = format!(r#"/tool book {{"party":"{party}"}}"#);
        assert!(world.deliver_from(FAMILY_PHONE, "ari", &asks));
        idle();
    }
    let sent = world.outbox.sent();
    let cards = sent.iter().filter_map(|(_, text)| {
        let (before, _) = text.split_once(" to Approve")?;
        Some(before.rsplit(' ').next()?.to_string())
    });
    let cards: Vec<_> = cards.collect();
    assert_eq!(cards.len(), 2, "{sent:?}");
    for (at, number) in cards.iter().enumerate() {
        assert!(world.deliver_from(FAMILY_PHONE, "ari", number));
        idle();
        let sent = world.outbox.sent();
        let booked = sent.iter().filter(|(_, text)| text.contains("booked"));
        assert_eq!(booked.count(), at + 1, "{number}: {sent:?}");
    }
}

#[test]
fn two_jobs_can_each_wait_for_a_yes() {
    let (world, _, scheduler) = waiting_jobs(&["lunch", "supper"]);
    let shown = world.ari_says("approve");
    assert!(shown.contains("approved and denied nothing"), "{shown}");
    let waiting = shown.matches("a job's request (Run `book` with {").count();
    assert_eq!(waiting, 2, "{shown}");
    scheduler.tick();
    assert_eq!(world.waiting(), 2);

    assert!(
        world
            .ari_says("deny 102")
            .contains("[This denied the request")
    );
    scheduler.tick();
    assert_eq!(world.waiting(), 1, "only the one it names");
    assert!(world.ari_says("101").contains("[This approved the request"));
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
}

/// Once more was said since the request, a yes to it runs only when the chat's turn says that it
/// still goes, and the job hears when it didn't.
#[test]
fn a_yes_after_more_talk_runs_only_if_the_chat_says_it_still_goes() {
    for (next, since, ran) in [
        (Brought::Asks("NO_REPLY"), "the person", true),
        (Brought::HoldsBack, "the person", false),
        (Brought::HoldsBack, "another session", false),
        (Brought::HoldsBack, "the turn that asked", false),
        (Brought::HoldsBack, "a message sent again", false),
    ] {
        let (world, _, scheduler) = match since {
            "the turn that asked" => brought(Brought::Asks("Hold off, the price went up.")),
            _ => waiting_jobs(&["dinner"]),
        };
        *world.model.brought.lock().unwrap() = Some(next);
        if since == "another session" {
            let (host, chat) = (
                world.daemon.sense_host().unwrap(),
                &CHAT["imessage:".len()..],
            );
            let line = "They have closed for good.";
            let key = "tool:send_message:cli:desk:call:digest";
            let recorder = world.daemon.outbound_recorder("send_message");
            recorder
                .send(&host, "imessage", chat, line, key, Some("cli:desk"))
                .unwrap();
        } else if since == "a message sent again" {
            world.in_store(
                "UPDATE side_effect_journal SET attempted_at_ms = attempted_at_ms + 1 \
                 WHERE rowid = (SELECT min(rowid) FROM side_effect_journal)",
            );
        } else if since == "the person" {
            world.ari_says("Only if it's under 80 a head.");
        }
        let shown = world.ari_says("approve 101");
        for part in ["more was said here since", "Run `book`", "`still_goes`"] {
            assert!(shown.contains(part), "{part} in {shown}");
        }
        assert!(!shown.contains("has the answer"), "{shown}");
        scheduler.tick();
        assert_eq!(world.waiting(), 0);
        let job = world.job_said("dinner");
        assert!(job.contains("Done with the table."), "{job}");
        assert_eq!(
            !job.contains("held it back, so it didn't run"),
            ran,
            "{job}"
        );
        // The one yes is used up either way.
        world.ari_says("approve 101");
        for _ in 0..2 {
            scheduler.tick();
        }
        assert_eq!(world.job_said("dinner"), job);
    }
}

/// The model here always lets it go, so only what it can't have read holds it back. Words that
/// failed are put before it whole instead.
#[test]
fn a_yes_never_runs_past_words_the_chats_turn_cannot_read() {
    for (words, before, ran) in [
        (vec![REFUSED], false, false),
        (vec![REFUSED, "Nice weather.", REFUSED], false, false),
        (vec![BROKEN], false, true),
        (vec!["Nice weather."], false, true),
        // Written before the request, but not read until after it.
        (vec![REFUSED], true, false),
    ] {
        let (world, _, scheduler) = waiting_jobs(&["dinner"]);
        for words in &words {
            assert!(world.deliver_from(FAMILY_PHONE, "ari", words));
            assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
        }
        if before {
            world.in_store(
                "UPDATE inbound_journal SET seq = -1 WHERE seq = \
                     (SELECT max(seq) FROM inbound_journal); \
                 UPDATE turn_attempts SET last_started_ms = last_started_ms + 1;",
            );
        }
        world.ari_says("approve 101");
        scheduler.tick();
        assert_eq!(world.waiting(), 0);
        let job = world.job_said("dinner");
        let held = job.contains("held it back, so it didn't run");
        assert_eq!(!held, ran, "{words:?} {before}: {job}");
        let requests = world.model.requests.lock().unwrap();
        let told = |part: &str| {
            let blocks = requests.iter().flat_map(|r| &r.messages);
            blocks.flat_map(|m| &m.content).any(|b| match b {
                ouro_core::ContentBlock::ToolResult { content, .. } => content.contains(part),
                ouro_core::ContentBlock::Text { text, .. } => text.contains(part),
                _ => false,
            })
        };
        assert_eq!(told("ask them what they wrote"), !ran, "{words:?}");
        assert_eq!(told(MEANWHILE), words == [BROKEN], "{words:?}");
    }
}

/// A long chat loses its oldest messages, and what was said since the request goes only after it.
/// The model here always lets it go, and a new request can be let go again.
#[test]
fn a_yes_never_runs_past_words_that_left_a_long_chat() {
    for cut in [false, true] {
        let (world, _, scheduler) = waiting_jobs(&["dinner"]);
        world.ari_says("Only if it is under 40.");
        let store = world.daemon.arc_store().unwrap();
        let kept = store.session_history_blob(CHAT).unwrap().unwrap();
        let mut kept: Vec<ouro_core::Message> = serde_json::from_str(&kept).unwrap();
        if cut {
            let said = |m: &ouro_core::Message| m.text().contains("under 40");
            let at = kept.iter().rposition(said).unwrap();
            kept.drain(..=at);
            let kept = serde_json::to_string(&kept).unwrap().replace('\'', "''");
            world.in_store(&format!(
                "UPDATE runtime_blobs SET body = '{kept}' WHERE key LIKE '%{CHAT}' AND authoritative = 1"
            ));
        }
        world.ari_says("approve 101");
        scheduler.tick();
        assert_eq!(world.waiting(), 0);
        let job = world.job_said("dinner");
        assert_eq!(job.contains("held it back, so it didn't run"), cut, "{job}");
    }
}

/// A picture is in front of the chat's turn, unless its model takes none. Of a document nobody can say how much it read, so that
/// holds one yes, and not the one to a request that came after it.
#[test]
fn a_yes_runs_past_a_picture_sent_since_and_not_past_a_document() {
    let png = &b"\x89PNG\r\n\x1a\npixels"[..];
    for (name, mime, bytes, words, ran) in [
        ("menu.png", "image/png", png, "Look at this.", true),
        ("menu.png", "image/png", png, NO_PICTURES, false),
        (
            "terms.pdf",
            "application/pdf",
            b"%PDF-1.4",
            "Look at this.",
            false,
        ),
    ] {
        let (world, clock, scheduler) = waiting_jobs(&["dinner"]);
        let staging = world.root.join("state/senses/staging");
        std::fs::create_dir_all(&staging).unwrap();
        let path = staging.join(name);
        std::fs::write(&path, bytes).unwrap();
        let file = ouro_sense_sdk::AttachmentRef {
            handle: format!("attachment:imessage:{name}"),
            mime: mime.into(),
            bytes: bytes.len() as u64,
            name: Some(name.into()),
            path: Some(path.to_string_lossy().into()),
        };
        world.sends_from(FAMILY_PHONE, "ari", words, vec![file]);
        world.idle();
        world.ari_says("approve 101");
        scheduler.tick();
        assert_eq!(world.waiting(), 0);
        let job = world.job_said("dinner");
        assert_eq!(!job.contains("held it back"), ran, "{name} {words}: {job}");

        jobs_made_in(CHAT, &["supper"], &world, &clock, Arc::default());
        world.ari_says("approve 102");
        scheduler.tick();
        assert_eq!(world.waiting(), 0);
        let job = world.job_said("supper");
        assert!(!job.contains("held it back"), "{name} {words}: {job}");
    }
}

/// A yes given on the machine doesn't pass through the chat, so the job's own turn reads what was
/// said there.
#[test]
fn a_yes_given_elsewhere_reads_what_was_said_in_the_jobs_chat() {
    for (words, asked, ran) in [
        (None, false, true),
        (Some("Nice weather."), true, true),
        (Some("Not today, please."), true, false),
        (Some(BROKEN), true, false),
        (Some(REFUSED), false, false),
    ] {
        let (world, _, _) = waiting_jobs(&["dinner"]);
        if let Some(words) = words {
            assert!(world.deliver_from(FAMILY_PHONE, "ari", words));
            assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
        }
        let store = world.daemon.arc_store().unwrap();
        let waits = store.list_approvals(None).unwrap().remove(0);
        let yes = ouro_core::policy::ApprovalAnswer {
            checkpoint_id: waits.id,
            digest: waits.digest,
            approved: true,
            actor_trust: Trust::Family,
        };
        let before = world.model.requests.lock().unwrap().len();
        let done =
            (world.daemon).decide_approval_arc(&yes, None, LaneName::Inner, world.model.clone());
        done.unwrap();
        let requests = world.model.requests.lock().unwrap();
        let questions = requests[before..]
            .iter()
            .filter(|r| crate::boot::is_still_asked(r));
        let questions: Vec<_> = questions
            .map(|r| r.messages.last().unwrap().text())
            .collect();
        assert_eq!(!questions.is_empty(), asked, "{words:?}: {questions:?}");
        if let Some(words) = words.filter(|_| asked) {
            assert!(questions[0].contains(words), "{questions:?}");
        }
        drop(requests);
        let job = world.job_said("dinner");
        assert_eq!(job.contains("tool result: booked"), ran, "{words:?}: {job}");
    }
}

/// Nothing runs while that turn has still to say, or when it never could, and the chat can't let
/// through what nobody said yes to.
#[test]
fn a_yes_after_more_talk_waits_for_the_turn_that_reads_it() {
    let (world, clock, scheduler) = waiting_jobs(&["dinner"]);
    let goes = |session: &str, clean: bool| {
        let store = world.daemon.arc_store().unwrap();
        let id = store.list_approvals(None).unwrap()[0].id.clone();
        let call = json!({"request": id, "still_goes": true});
        let mut req = TurnRequest::new(session, &format!("/tool ask_for_yes {call}"));
        req.inbound_key = Some(world.next_key("goes"));
        req.trust = Trust::Family;
        req.clean_context = clean;
        let ran = world.daemon.run_turn_arc(&req, Arc::new(SyntheticModel));
        ran.unwrap().text
    };
    assert!(
        goes(CHAT, false).contains("nobody has said yes"),
        "before a yes"
    );
    world.ari_says("Hold on.");
    *world.model.brought.lock().unwrap() = Some(Brought::HoldsBack);
    world.ari_says("approve 101");
    world.in_store(
        "UPDATE turn_attempts SET status = 'pending' WHERE inbound_key = \
         (SELECT idempotency_key FROM inbound_journal ORDER BY seq DESC LIMIT 1)",
    );
    scheduler.tick();
    assert_eq!(world.waiting(), 1, "its turn hasn't said");
    assert!(
        goes("imessage:sam", false).contains("no job waits"),
        "elsewhere"
    );
    let blind = goes(CHAT, true);
    assert!(
        blind.contains("isn't all in front of you"),
        "without the chat: {blind}"
    );
    clock.advance(16 * 60 * 1000);
    scheduler.tick();
    assert_eq!(
        world.waiting(),
        1,
        "its turn hasn't said, however late it is"
    );
}

/// The yes came in time, so how long the chat takes to look at it doesn't lose it.
#[test]
fn a_yes_given_in_time_outlasts_the_request_while_its_chat_looks() {
    for objects in [false, true] {
        let (world, clock, scheduler) = waiting_jobs(&["dinner"]);
        world.ari_says("Nice weather.");
        *world.model.brought.lock().unwrap() = Some(Brought::LooksLong);
        clock.advance(14 * 60 * 1000);
        assert!(world.deliver_from(FAMILY_PHONE, "ari", &world.numbered("approve 101")));
        world.model.wait_until_held();
        clock.advance(2 * 60 * 1000);
        scheduler.tick();
        assert_eq!(world.waiting(), 1, "the chat still looks");
        if objects {
            assert!(world.deliver_from(FAMILY_PHONE, "ari", "Stop, they have closed."));
        }
        world.model.release();
        world.idle();
        // As after a restart: only what is saved says how far it came.
        for _ in 0..3 {
            world.goes_on();
        }
        let job = world.job_said("dinner");
        assert_eq!(world.ran("dinner"), usize::from(!objects), "{job}");
        assert_eq!(job.contains("held it back"), objects, "{job}");
        assert_eq!(world.waiting(), 0);
    }
}

/// A look that never comes to an answer runs nothing, and both hear why.
#[test]
fn a_yes_nobody_could_look_at_runs_nothing_and_is_asked_for_afresh() {
    for late in [false, true] {
        let (world, clock, scheduler) = waiting_jobs(&["dinner"]);
        world.ari_says("Hold on.");
        *world.model.brought.lock().unwrap() = Some(Brought::NeverLooks);
        assert!(world.deliver_from(FAMILY_PHONE, "ari", &world.numbered("approve 101")));
        world.idle();
        if late {
            clock.advance(16 * 60 * 1000);
        }
        *world.model.brought.lock().unwrap() = None;
        for _ in 0..3 {
            scheduler.tick();
            world.idle();
        }
        let job = world.job_said("dinner");
        assert_eq!(world.ran("dinner"), 0, "{job}");
        assert!(job.contains("approved the request"), "{job}");
        assert!(job.contains("in time"), "{job}");
        assert!(job.contains("ask for it again"), "{job}");
        assert!(!job.contains("held it back"), "{job}");
        assert_eq!(world.waiting(), 0);
        let requests = world.model.requests.lock().unwrap();
        let told = (requests.iter())
            .filter(|r| {
                r.messages
                    .last()
                    .is_some_and(|m| m.text().contains("so it didn't run"))
            })
            .filter(|r| r.messages.iter().any(|m| m.text().contains("Hold on.")))
            .count();
        assert_eq!(told, 1, "their chat hears it once");
    }
}

/// Only the answer that came in time outlasts the request, and only once its chat lets it.
#[test]
fn a_late_approval_from_elsewhere_rides_on_no_answer_given_in_time() {
    for answer in ["approve 101", "deny 101"] {
        let (world, clock, scheduler) = waiting_jobs(&["dinner"]);
        world.ari_says("Hold on.");
        *world.model.brought.lock().unwrap() = Some(Brought::NeverLooks);
        assert!(world.deliver_from(FAMILY_PHONE, "ari", &world.numbered(answer)));
        world.idle();
        clock.advance(16 * 60 * 1000);
        let store = world.daemon.arc_store().unwrap();
        let cp = store.list_approvals(None).unwrap().remove(0);
        let late = ouro_core::policy::ApprovalAnswer {
            checkpoint_id: cp.id,
            digest: cp.digest,
            approved: true,
            actor_trust: Trust::Family,
        };
        let model: Arc<dyn ModelExecutor> = world.model.clone();
        let ran = (world.daemon).decide_approval_arc(&late, None, LaneName::Inner, model);
        assert!(ran.is_err(), "{answer}");
        *world.model.brought.lock().unwrap() = None;
        for _ in 0..3 {
            scheduler.tick();
            world.idle();
        }
        let job = world.job_said("dinner");
        assert_eq!(world.ran("dinner"), 0, "{answer}: {job}");
        let heard = match answer {
            "deny 101" => "denied by the approver",
            _ => "couldn't check",
        };
        let kept = store.session_history_blob("scheduled:dinner").unwrap();
        assert!(kept.unwrap().contains(heard), "{answer}: {job}");
    }
}

/// The job's own try at going on may have failed by then, and the yes still waits for the next.
#[test]
fn a_late_no_from_elsewhere_takes_no_yes_whose_job_is_trying_again() {
    let (world, clock, scheduler) = waiting_jobs(&["dinner"]);
    world.ari_says("approve 101");
    let store = world.daemon.arc_store().unwrap();
    let cp = store.list_approvals(None).unwrap().remove(0);
    let tried = format!("asks_owed:{}", cp.id);
    store.incr_counter(&tried, 1).unwrap();
    clock.advance(16 * 60 * 1000);
    let late = ouro_core::policy::ApprovalAnswer {
        checkpoint_id: cp.id,
        digest: cp.digest,
        approved: false,
        actor_trust: Trust::Family,
    };
    let model: Arc<dyn ModelExecutor> = world.model.clone();
    let ended = (world.daemon).decide_approval_arc(&late, None, LaneName::Inner, model);
    assert!(ended.is_err());
    scheduler.tick();
    world.idle();
    assert_eq!(world.ran("dinner"), 1, "{}", world.job_said("dinner"));
}

/// Only the request holds what its step had done by then, so that is saved before it ends.
#[test]
fn a_job_keeps_what_else_its_step_did_when_its_call_never_runs() {
    for (does, ends) in [
        (Brought::Asks("NO_REPLY"), "Nobody answered in time"),
        (Brought::Says("NO_REPLY"), "without asking anybody"),
        (Brought::HoldsBack, "held it back"),
    ] {
        let (world, clock) = World::at_send_time();
        let held = matches!(does, Brought::HoldsBack);
        *world.model.brought.lock().unwrap() = Some(does);
        let scheduler = jobs_made_in("imessage:ari", &["supper"], &world, &clock, Arc::default());
        if held {
            world.outbox.wait_for(1);
            world.ari_says("Hold on.");
            world.ari_says("approve 101");
        }
        if ends == "Nobody answered in time" {
            clock.advance(16 * 60 * 1000);
        }
        for _ in 0..3 {
            scheduler.tick();
            world.idle();
        }
        let job = world.job_said("supper");
        assert!(job.contains(ends), "{ends}: {job}");
        let store = world.daemon.arc_store().unwrap();
        let kept = store.session_history_blob("scheduled:supper").unwrap();
        let kept = kept.unwrap();
        assert_eq!(kept.matches("soup and bread").count(), 1, "{ends}: {kept}");
        assert_eq!(world.ran("supper"), 0, "{ends}");
    }
}

/// The daemon stopped with the yes in the journal and before it was kept as the answer.
#[test]
fn a_yes_only_the_journal_has_still_came_in_time() {
    let (mut world, clock, scheduler) = waiting_jobs(&["dinner"]);
    world.in_store(
        "CREATE TRIGGER cut BEFORE INSERT ON side_effect_payloads \
         WHEN NEW.idempotency_key LIKE '%answer%' BEGIN SELECT RAISE(ABORT, 'cut off'); END",
    );
    world.ari_says("approve 101");
    world.in_store(
        "DROP TRIGGER cut; UPDATE turn_attempts SET status = 'pending' WHERE inbound_key = \
         (SELECT idempotency_key FROM inbound_journal \
          WHERE json_extract(payload, '$.ask.answers[0]') IS NOT NULL)",
    );
    clock.advance(16 * 60 * 1000);
    scheduler.tick();
    let job = world.job_said("dinner");
    assert!(!job.contains("didn't run"), "{job}");
    world.plugin.take().unwrap().shutdown();
    let host = world.daemon.sense_host().unwrap();
    while host.is_connected("imessage") {
        std::thread::sleep(Duration::from_millis(5));
    }
    let (_, token) = ensure_sense_token(&world.root, "imessage").unwrap();
    world.plugin = Some(connect(&host, "imessage", &token, world.outbox.clone()));
    for _ in 0..3 {
        world.idle();
        scheduler.tick();
    }
    assert_eq!(world.ran("dinner"), 1, "{}", world.job_said("dinner"));
}

/// A look its chat can't take for a day is given up like a request nobody could be asked.
#[test]
fn a_yes_whose_chat_went_away_for_good_is_given_up() {
    for left in ["pending", "running"] {
        let (mut world, clock, scheduler) = waiting_jobs(&["dinner"]);
        world.ari_says("Hold on.");
        *world.model.brought.lock().unwrap() = Some(Brought::NeverLooks);
        assert!(world.deliver_from(FAMILY_PHONE, "ari", &world.numbered("approve 101")));
        world.idle();
        world.plugin.take().unwrap().shutdown();
        let host = world.daemon.sense_host().unwrap();
        while host.is_connected("imessage") {
            std::thread::sleep(Duration::from_millis(5));
        }
        world.in_store(&format!(
            "UPDATE turn_attempts SET status = '{left}', last_error = 'its sense is gone' \
             WHERE inbound_key = (SELECT json_extract(payload, '$.turn') FROM side_effect_payloads \
              WHERE idempotency_key LIKE 'decisions:ask_answer:%')",
        ));
        clock.advance(60 * 60 * 1000);
        scheduler.tick();
        let job = world.job_said("dinner");
        assert!(!job.contains("didn't run"), "the chat may come back: {job}");
        clock.advance(24 * 60 * 60 * 1000);
        for _ in 0..3 {
            scheduler.tick();
        }
        let job = world.job_said("dinner");
        assert_eq!(world.ran("dinner"), 0);
        assert!(job.contains("couldn't check"), "{job}");
    }
}

/// A yes that comes while a turn runs gets one of its own, which is told who objected.
#[test]
fn a_yes_after_more_talk_never_joins_a_turn_that_would_miss_an_objection() {
    let (world, _, scheduler) = waiting_jobs(&["dinner"]);
    *world.model.brought.lock().unwrap() = Some(Brought::HoldsBack);
    // A turn with one more step to take, where it reads what came meanwhile.
    let ask = format!(r#"/tool sense_status {{"note":"{HOLD}"}}"#);
    assert!(world.deliver_from(FAMILY_PHONE, "ari", &ask));
    world.model.wait_until_held();
    assert!(world.deliver_from(FAMILY_PHONE, "ari", &world.numbered("approve 101")));
    assert!(world.deliver_from(GUEST_PHONE, "ari", "Don't, they have closed."));
    world.model.release();
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    let requests = world.model.requests.lock().unwrap();
    let told = requests.iter().any(|r| {
        let read = r.messages.iter().map(ouro_core::Message::text);
        let read = read.collect::<Vec<_>>().join("\n");
        read.contains("more was said here since")
            && read.contains("wrote this in the chat meanwhile")
    });
    assert!(told);
    drop(requests);
    scheduler.tick();
    assert!(world.job_said("dinner").contains("held it back"));
}

/// One iMessage chat can go by two names, and what was said under either is said in it.
#[test]
fn a_yes_hears_what_was_said_under_the_chats_other_name() {
    let names = ["iMessage;-;+15550100002", "any;-;+15550100002"];
    for (asked_in, said_in) in [(names[0], names[1]), (names[1], names[0])] {
        for limit in [None, Some("Not if it costs over fifty.")] {
            let (world, clock) = World::at_send_time();
            assert!(world.deliver_from(FAMILY_PHONE, asked_in, "hello"));
            world.only_what_comes_now();
            let made_by = format!("imessage:{asked_in}");
            let scheduler = jobs_made_in(&made_by, &["dinner"], &world, &clock, Arc::default());
            world.outbox.wait_for(1);
            *world.model.brought.lock().unwrap() = Some(Brought::HoldsBack);
            if let Some(limit) = limit {
                assert!(world.deliver_from(FAMILY_PHONE, said_in, limit));
                world.idle();
                // As an older version kept it, and with nothing the agent wrote after it.
                let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(&world.root)).unwrap();
                let moved = "UPDATE inbound_journal SET payload = \
                     json_set(payload, '$.params.conversation_id', ?1) WHERE instr(payload, ?2) \
                     AND json_extract(payload, '$.params.transport_meta.relay') IS NULL";
                assert_eq!(db.execute(moved, [said_in, limit]).unwrap(), 1);
                world
                    .in_store("DELETE FROM side_effect_journal WHERE idempotency_key GLOB 'out:*'");
            }
            let yes = world.numbered("approve 101");
            assert!(world.deliver_from(FAMILY_PHONE, asked_in, &yes));
            world.idle();
            scheduler.tick();
            assert_eq!(world.waiting(), 0);
            let job = world.job_said("dinner");
            let held = job.contains("held it back");
            assert_eq!(held, limit.is_some(), "{asked_in} {limit:?}: {job}");
        }
    }
}

/// A bare "approve" may mean a request that just ran out, whichever of the chat's names it was
/// put under.
#[test]
fn a_bare_approve_may_mean_a_request_that_ran_out_under_the_chats_other_name() {
    let names = ["iMessage;-;+15550100002", "any;-;+15550100002"];
    for made_in in names {
        let (world, clock) = World::at_send_time();
        assert!(world.deliver_from(FAMILY_PHONE, names[0], "hello"));
        world.only_what_comes_now();
        let made_by = format!("imessage:{made_in}");
        jobs_made_in(&made_by, &["dinner"], &world, &clock, Arc::default());
        world.outbox.wait_for(1);
        clock.advance(10 * 60 * 1000);
        let scheduler = jobs_made_in(&made_by, &["supper"], &world, &clock, Arc::default());
        world.outbox.wait_for(2);
        clock.advance(6 * 60 * 1000);
        assert!(world.deliver_from(FAMILY_PHONE, names[0], "approve"));
        world.idle();
        scheduler.tick();
        let waits = world.waiting();
        let yes = world.numbered("approve 102");
        assert!(world.deliver_from(FAMILY_PHONE, names[0], &yes));
        world.idle();
        scheduler.tick();
        assert_eq!(world.waiting() + 1, waits, "{made_in}");
        let job = world.job_said("supper");
        assert!(job.contains("Done with the table."), "{made_in}: {job}");
    }
}

/// A try that failed before the answer came holds nothing back once it has.
#[test]
fn a_yes_is_used_at_once_after_a_try_that_failed_before_it() {
    let (world, _, scheduler) = waiting_jobs(&["dinner"]);
    world.request_is("unknown", "");
    scheduler.tick();
    world.ari_says("approve 101");
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
    assert!(world.job_said("dinner").contains("Done with the table."));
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
    assert!(world.deliver_from(GUEST_PHONE, "ari", &world.numbered("approve 101")));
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
fn who_asked_can_deny_a_numbered_request_they_may_not_approve() {
    let (world, _, _scheduler) = waiting_jobs(&["dinner"]);
    let friend = world.root.join("friends/friend-guest.json");
    let seat = std::fs::read_to_string(&friend).unwrap();
    std::fs::write(&friend, seat.replace("acquaintance", "friend")).unwrap();
    // As if a friend had asked for a call that needs Family.
    let asked = rusqlite::Connection::open(ouro_arc::bundle_db_path(&world.root))
        .unwrap()
        .execute(
            "UPDATE side_effect_payloads \
             SET payload = json_set(payload, '$.asker_trust', 'friend') \
             WHERE idempotency_key LIKE 'decisions:ask:%'",
            [],
        )
        .unwrap();
    assert_eq!(asked, 1);
    let shown = world.says(GUEST_PHONE, "approve 101");
    assert!(
        shown.contains("only someone with Family trust can"),
        "{shown}"
    );
    let shown = world.says(GUEST_PHONE, "deny 101");
    assert!(shown.contains("[This denied the request"), "{shown}");
}

/// The scheduler can only get to it after the request would have run out.
#[test]
fn a_yes_given_in_time_runs_however_late_the_job_goes_on() {
    let (world, clock, scheduler) = waiting_jobs(&["dinner"]);
    world.ari_says("approve 101");
    clock.advance(16 * 60 * 1000);
    scheduler.tick();
    scheduler.tick();
    let job = world.job_said("dinner");
    assert_eq!(world.ran("dinner"), 1, "{job}");
    assert_eq!(world.waiting(), 0);
}

#[test]
fn a_yes_given_after_the_request_ran_out_approves_nothing() {
    let (world, clock, scheduler) = waiting_jobs(&["dinner"]);
    clock.advance(16 * 60 * 1000);
    world.ari_says("approve 101");
    scheduler.tick();
    let job = world.job_said("dinner");
    assert!(job.contains("Nobody answered in time"), "{job}");
    assert_eq!(world.ran("dinner"), 0, "{job}");
}

#[test]
fn a_question_nothing_confirmed_is_answered_by_its_number() {
    let (world, _, scheduler) = waiting_jobs(&["dinner"]);
    rusqlite::Connection::open(ouro_arc::bundle_db_path(&world.root))
        .unwrap()
        .execute_batch(
            "UPDATE side_effect_journal SET status = 'unknown', receipt = NULL \
             WHERE idempotency_key LIKE '%ask:%'",
        )
        .unwrap();
    let shown = world.ari_says("approve");
    assert!(shown.contains("approved and denied nothing"), "{shown}");
    let shown = world.ari_says("approve 101");
    assert!(shown.contains("[This approved the request"), "{shown}");
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
}

#[test]
fn a_yes_from_before_its_request_was_out_approves_nothing() {
    let (world, clock, scheduler) = waiting_jobs(&["dinner"]);
    // As it stands while the message is still on its way.
    world.request_is("attempted", "");
    let shown = world.ari_says("approve 101");
    assert!(shown.contains("approved and denied nothing"), "{shown}");
    scheduler.tick();
    assert_eq!(world.waiting(), 1);

    world.request_is("unknown", "");
    let shown = world.ari_says("approve");
    assert!(
        shown.contains("one that nothing confirms has arrived"),
        "{shown}"
    );
    assert!(
        !shown.contains(&world.numbered("101")),
        "only the request shows its number: {shown}"
    );
    assert!(world.ari_says("approve 101").contains("[This approved"));
    clock.advance(60 * 1000);
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
}

#[test]
fn a_long_request_is_shown_whole_before_a_yes_counts() {
    let (world, clock) = World::at_send_time();
    let scheduler = jobs_made_in("imessage:ari", &["party"], &world, &clock, Arc::default());
    let asked: Vec<String> = (world.outbox.sent().into_iter().map(|s| s.1)).collect();
    let (last, parts) = asked.split_last().unwrap();
    assert!(parts.len() > 1, "{asked:?}");
    let would_run = json!({"for": "nine", "note": party_note()});
    assert_eq!(shown_in(parts.iter()), would_run);
    assert!(last.contains(&world.numbered("approve 101")), "{last}");
    assert!(!parts.iter().any(|part| part.contains("Send \"approve")));

    // Without one of its parts no yes counts.
    world.request_is("cleared", ":1");
    let shown = world.ari_says("approve 101");
    assert!(shown.contains("approved and denied nothing"), "{shown}");

    world.request_is("unknown", ":1");
    world.in_store(
        "INSERT INTO runtime_blobs(key, body) SELECT 'send-check:' || idempotency_key, \
             '{\"detail\": \"\", \"partial\": 1}' \
         FROM side_effect_journal WHERE idempotency_key GLOB 'ask:*:1'",
    );
    let shown = world.ari_says("approve 101");
    assert!(shown.contains("approved and denied nothing"), "{shown}");

    world.request_is("receipt", ":1");
    assert!(world.ari_says("approve 101").contains("[This approved"));
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
}

#[test]
fn a_job_whose_call_cannot_be_shown_is_told_so() {
    let (world, _, scheduler) = waiting_jobs(&["dinner"]);
    // As if its arguments had been damaged before anyone was asked.
    world.in_store(
        "DELETE FROM side_effect_payloads WHERE idempotency_key LIKE '%ask:%'; \
         DELETE FROM side_effect_journal WHERE idempotency_key LIKE '%ask:%'; \
         UPDATE approvals SET body = json_set(body, '$.tool_call.input', json('{}'));",
    );
    let asked = world.outbox.sent().len();
    scheduler.tick();
    world.idle();
    scheduler.tick();
    assert_eq!(world.outbox.sent().len(), asked);
    let job = world.job_said("dinner");
    assert!(job.contains("couldn't be shown whole"), "{job}");
}

#[test]
fn the_rest_of_a_long_request_waits_for_the_part_before_it() {
    let (world, clock) = World::at_send_time();
    let scheduler = jobs_made_in("imessage:ari", &["party"], &world, &clock, Arc::default());
    let asked = world.outbox.sent();
    // As if the daemon had stopped once the first part was out.
    world.in_store(
        "DELETE FROM side_effect_journal WHERE idempotency_key GLOB 'ask:*' \
             AND idempotency_key NOT GLOB 'ask:*:0';",
    );
    scheduler.tick();
    assert_eq!(world.outbox.sent()[asked.len()..], asked[1..]);
}

#[test]
fn in_a_group_only_the_person_who_asked_for_the_job_answers_for_it() {
    let (world, clock) = World::at_send_time();
    let sam = json!({
        "id": "friend-sam", "name": "Sam", "trustLevel": "family",
        "externalIds": [{"provider": "imessage", "externalId": "+15550100003"}],
    });
    write_file(&world.root, "friends/friend-sam.json", &sam.to_string());
    let say = |sender: &str, text: &str| {
        let message = InboundParams {
            idempotency_key: world.next_key("inbound"),
            transport: "imessage".into(),
            conversation_id: "club".into(),
            thread_id: None,
            sender_external_id: sender.into(),
            sent_at: 1_000,
            content_blocks: vec![ContentBlock::Text { text: text.into() }],
            attachments: vec![],
            transport_meta: json!({"is_group": true, "chat_name": "Book club"}),
        };
        let plugin = world.plugin.as_ref().unwrap();
        assert!(plugin.send_inbound(&message).unwrap().accepted);
        assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
        let requests = world.model.requests.lock().unwrap();
        let mut shown = requests.iter().rev().map(|r| r.messages.last().unwrap());
        (shown.find(|m| m.role == Role::User && m.text().contains(text)))
            .unwrap()
            .text()
    };
    say(FAMILY_PHONE, "hello");
    world.only_what_comes_now();
    // Nothing says who asked for lunch.
    let jobs = ["dinner", "lunch"];
    let scheduler = jobs_made_in("imessage:club", &jobs, &world, &clock, Arc::default());
    let store = world.daemon.arc_store().unwrap();
    store.task_asked_by("dinner", "friend-ari").unwrap();
    let asked = world.outbox.sent();
    let number = |job: &str| {
        let (_, text) = (asked.iter())
            .find(|(_, text)| text.contains(&format!("\"{job}\" is waiting for a yes")))
            .unwrap();
        [world.numbered("101"), world.numbered("102")]
            .into_iter()
            .find(|n| text.contains(&**n))
            .unwrap()
    };
    let (dinner, lunch) = (number("Book dinner"), number("Book lunch"));

    for word in ["approve", "deny"] {
        let shown = say("+15550100003", &format!("{word} {dinner}"));
        assert!(
            shown.contains("only the person who asked for the job"),
            "{shown}"
        );
    }
    let shown = say(FAMILY_PHONE, &format!("approve {lunch}"));
    assert!(shown.contains("ouro-v2 approvals"), "{shown}");
    scheduler.tick();
    assert_eq!(world.waiting(), 2);

    let shown = say(FAMILY_PHONE, &format!("approve {dinner}"));
    assert!(shown.contains("[This approved"), "{shown}");
    scheduler.tick();
    assert_eq!(world.waiting(), 1);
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

/// The chat that made the job `dinner` cancels it.
fn cancel_dinner(world: &World, clock: &Arc<ouro_core::ManualClock>) {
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
}

#[test]
fn a_cancelled_job_asks_nothing_more_and_never_goes_on() {
    let (world, clock, scheduler) = waiting_jobs(&["dinner"]);
    cancel_dinner(&world, &clock);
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

/// Telegram, where Ari is `7`.
fn telegram_with_ari(world: &World) -> SenseClient {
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
    connect(&host, "telegram", &token, Arc::clone(&world.outbox))
}

#[test]
fn a_yes_that_replies_to_the_very_question_approves_it() {
    let (world, clock) = World::at_send_time();
    let plugin = telegram_with_ari(&world);
    let says = |text: &str, meta: Value| {
        let message = InboundParams {
            idempotency_key: world.next_key("inbound"),
            transport: "telegram".into(),
            conversation_id: "77".into(),
            thread_id: None,
            sender_external_id: "7".into(),
            sent_at: 1_000,
            content_blocks: vec![ContentBlock::Text { text: text.into() }],
            attachments: vec![],
            transport_meta: meta,
        };
        plugin.send_inbound(&message).unwrap();
        world.idle();
    };
    says("hello", json!({}));
    world.only_what_comes_now();
    let scheduler = jobs_made_in("telegram:77", &["dinner"], &world, &clock, Arc::default());
    assert_eq!(world.outbox.wait_for(1)[0].0, "77");
    let yes_to = |message: &str| {
        says("yes", json!({"reply_to": {"message_id": message}}));
        scheduler.tick();
        world.waiting()
    };
    assert_eq!(yes_to("another"), 1);
    assert_eq!(yes_to("imsg-1"), 0);
}

/// The job can't always go on at once, and no turn in the chat reads what is written after the yes
/// for it.
#[test]
fn what_is_said_between_the_yes_and_the_run_still_counts() {
    for (words, asked, ran) in [
        (None, false, true),
        (Some("Nice weather."), true, true),
        (Some("Not today, please."), true, false),
        (Some(REFUSED), false, false),
    ] {
        let (world, ..) = waiting_jobs(&["dinner"]);
        world.ari_says("approve 101");
        if let Some(words) = words {
            world.ari_says(words);
        }
        let before = world.model.requests.lock().unwrap().len();
        world.goes_on();
        let requests = world.model.requests.lock().unwrap();
        let mut questions = (requests[before..].iter()).filter(|r| crate::boot::is_still_asked(r));
        assert_eq!(questions.next().is_some(), asked, "{words:?}");
        drop(requests);
        let job = world.job_said("dinner");
        assert_eq!(job.contains("tool result: booked"), ran, "{words:?}: {job}");
    }
}

/// Asked whether it still goes, this model would stop it.
#[test]
fn a_yes_to_one_request_says_nothing_about_another() {
    let (world, ..) = waiting_jobs(&["dinner", "lunch"]);
    world.ari_says("approve 101");
    world.ari_says("approve 102");
    for _ in 0..2 {
        world.goes_on();
    }
    for job in ["dinner", "lunch"] {
        let said = world.job_said(job);
        assert!(said.contains("tool result: booked"), "{said}");
    }
}

/// With the agent off nobody can read what was said in the chat, so the request goes on waiting.
#[test]
fn a_yes_given_while_the_agent_is_off_uses_nothing_up() {
    let (world, _, _) = waiting_jobs(&["dinner"]);
    let store = world.daemon.arc_store().unwrap();
    let waits = store.list_approvals(None).unwrap().remove(0);
    let yes = ouro_core::policy::ApprovalAnswer {
        checkpoint_id: waits.id,
        digest: waits.digest,
        approved: true,
        actor_trust: Trust::Family,
    };
    let approve = || {
        let model = world.model.clone();
        (world.daemon).decide_approval_arc(&yes, None, LaneName::Inner, model)
    };
    let host = world.daemon.sense_host().unwrap();
    world.daemon.detach_sense_host();
    let why = approve().unwrap_err().to_string();
    assert!(why.contains("start it, then approve this again"), "{why}");
    assert_eq!(world.waiting(), 1);
    world.daemon.attach_sense_host(host);
    approve().unwrap();
    assert!(world.job_said("dinner").contains("tool result: booked"));
}

/// A thread has a history of its own, so what was said there isn't in the chat's.
#[test]
fn a_yes_is_weighed_against_what_was_said_in_the_chats_other_threads() {
    for (words, picture, ran) in [
        ("Only before nine.", false, true),
        (BROKEN, false, true),
        (REFUSED, false, false),
        ("Look at this.", true, false),
    ] {
        let (world, clock) = World::at_send_time();
        let plugin = telegram_with_ari(&world);
        let says = |text: &str, thread: Option<&str>, picture: bool| {
            let attachments = match picture {
                true => vec![ouro_sense_sdk::AttachmentRef {
                    handle: "attachment:telegram:1".into(),
                    mime: "image/png".into(),
                    bytes: 3,
                    name: Some("menu.png".into()),
                    path: None,
                }],
                false => vec![],
            };
            let message = InboundParams {
                idempotency_key: world.next_key("inbound"),
                transport: "telegram".into(),
                conversation_id: "77".into(),
                thread_id: thread.map(Into::into),
                sender_external_id: "7".into(),
                sent_at: 1_000,
                content_blocks: vec![ContentBlock::Text { text: text.into() }],
                attachments,
                transport_meta: json!({}),
            };
            plugin.send_inbound(&message).unwrap();
            world.idle();
        };
        says("hello", None, false);
        world.only_what_comes_now();
        jobs_made_in("telegram:77", &["dinner"], &world, &clock, Arc::default());
        world.outbox.wait_for(1);
        says(words, Some("5"), picture);
        says(&world.numbered("approve 101"), None, false);
        world.goes_on();
        assert_eq!(world.waiting(), 0, "{words}");
        let job = world.job_said("dinner");
        assert_eq!(job.contains("tool result: booked"), ran, "{words}: {job}");
        let requests = world.model.requests.lock().unwrap();
        let shown = |r: &ModelRequest| {
            let said = r.messages.iter().map(ouro_core::Message::text);
            let said = said.collect::<String>();
            said.contains(MEANWHILE) && said.contains(words)
        };
        assert_eq!(requests.iter().any(shown), words != REFUSED, "{words}");
    }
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
        world.idle();
        clock.advance(60 * 60 * 1000);
    }
    let store = world.daemon.arc_store().unwrap();
    assert!(store.counters_with_prefix("asks_owed:").unwrap().is_empty());
    let stopped = |(_, text): &(String, String)| text.contains("The job that asked a request");
    assert_eq!(world.outbox.sent().iter().filter(|s| stopped(s)).count(), 1);
}

#[test]
fn news_that_a_job_stopped_still_arrives_when_the_model_refuses_its_turn() {
    let (world, clock) = World::at_send_time();
    let fails = Arc::new(AtomicUsize::new(usize::MAX));
    let scheduler = jobs_made_in(CHAT, &["dinner"], &world, &clock, fails);
    *world.model.brought.lock().unwrap() = Some(Brought::Refuses);
    world.ari_says("approve 101");
    world.only_what_comes_now();
    for _ in 0..14 {
        scheduler.tick();
        world.idle();
        clock.advance(60 * 60 * 1000);
    }
    let sent = world.texts();
    let told = |t: &&String| {
        t.contains("news of the job I started") && t.contains("That job stopped before it was done")
    };
    assert_eq!(sent.iter().filter(told).count(), 1, "{sent:?}");
    assert!(!sent.iter().any(|t| t.contains("your message")), "{sent:?}");
}

/// The daemon that claimed the approved call stopped, and left the approval as `stage`.
fn check_goes_on_after(stage: &Value) {
    let (world, _, scheduler) = waiting_jobs(&["dinner"]);
    world.ari_says("approve 101");
    let store = world.daemon.arc_store().unwrap();
    let id = store.list_approvals(None).unwrap()[0].id.clone();
    store.incr_counter(&format!("asks_owed:{id}"), 1).unwrap();
    let left = rusqlite::Connection::open(ouro_arc::bundle_db_path(&world.root))
        .unwrap()
        .execute(
            "UPDATE approvals SET body = json_set(body, '$.stage', json(?1))",
            [stage.to_string()],
        );
    assert_eq!(left.unwrap(), 1);
    scheduler.tick();
    assert_eq!(world.waiting(), 0, "{stage}");
    scheduler.tick();
    let said = world.job_said("dinner");
    assert_eq!(said.matches("Done with the table.").count(), 1, "{said}");
}

#[test]
fn a_job_whose_daemon_stopped_during_the_approved_call_goes_on() {
    check_goes_on_after(&json!({"stage": "executing", "approved": true}));
}

#[cfg(unix)]
#[test]
fn a_job_goes_on_when_another_program_has_its_stopped_daemons_number() {
    let mut other = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    check_goes_on_after(&json!({
        "stage": "executing", "approved": true, "claim_id": "claim-1-aa@long ago",
        "owner_pid": other.id(), "owner_host": ouro_core::turn::local_host_id(),
        "lease_expires_at_ms": 1,
    }));
    other.kill().unwrap();
    other.wait().unwrap();
}

/// A job's turn went on after the yes, and its daemon stopped: while it ran when `running`, else
/// once it had failed. Its model fails as often as the count says, and the job asked with the id.
fn stopped_as_it_went_on(
    running: bool,
) -> (
    World,
    Arc<ouro_core::ManualClock>,
    ouro_daemon::BackgroundScheduler,
    Arc<AtomicUsize>,
    String,
) {
    let (world, clock) = World::at_send_time();
    let left = Arc::new(AtomicUsize::new(usize::MAX));
    let scheduler = jobs_made_in("imessage:ari", &["dinner"], &world, &clock, left.clone());
    let store = world.daemon.arc_store().unwrap();
    let id = store.list_approvals(None).unwrap()[0].id.clone();
    let turn = || {
        let turn = store.turn_attempt(&format!("asks_owed:{id}:0"));
        turn.unwrap().map(|t| t.status)
    };
    world.ari_says("approve 101");
    for _ in 0..4 {
        if turn().is_none() {
            scheduler.tick();
            clock.advance(60 * 60 * 1000);
        }
    }
    assert_eq!(turn(), Some(ouro_arc::TurnStatus::Pending));

    // As the daemon that ran it left it.
    let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(&world.root)).unwrap();
    let gone = r#"{"boot": "gone", "owner_pid": 999999999, "owner_start": 0}"#;
    let changed = db.execute(
        "UPDATE inbound_journal SET payload = json_set(payload, '$.owner', json(?1), \
         '$.command', json('false')) WHERE idempotency_key LIKE 'asks_owed:%'",
        [gone],
    );
    assert_eq!(changed.unwrap(), 1);
    if running {
        let changed = db.execute(
            "UPDATE turn_attempts SET status = 'running', last_error = NULL \
             WHERE inbound_key LIKE 'asks_owed:%'",
            [],
        );
        assert_eq!(changed.unwrap(), 1);
    }
    (world, clock, scheduler, left, id)
}

/// The next daemon goes on with that same turn, whose model first fails `fails` more times, and
/// nothing else runs or tells of it.
fn check_stopped_as_it_went_on(running: bool, fails: usize) {
    let (world, clock, scheduler, left, id) = stopped_as_it_went_on(running);
    let store = world.daemon.arc_store().unwrap();
    let turn = |round: u32| {
        let turn = store.turn_attempt(&format!("asks_owed:{id}:{round}"));
        turn.unwrap().map(|t| t.status)
    };
    left.store(fails, Ordering::SeqCst);
    let resumed = world.daemon.interrupted_turns().unwrap();
    assert!(resumed.is_empty(), "run beside the scheduler: {resumed:?}");
    assert_eq!(turn(0), Some(ouro_arc::TurnStatus::Pending));
    for _ in 0..=fails {
        assert!(!world.job_said("dinner").contains("Done with the table."));
        scheduler.tick();
        clock.advance(60 * 60 * 1000);
    }
    let said = world.job_said("dinner");
    assert_eq!(said.matches("Done with the table.").count(), 1, "{said}");
    assert_eq!(turn(0), Some(ouro_arc::TurnStatus::Completed));
    assert_eq!(turn(1), None, "the job was run again");
    assert!(store.counters_with_prefix("asks_owed:").unwrap().is_empty());
    let tasks = store.list_scheduled_tasks().unwrap();
    let told = |t: &ouro_arc::ScheduledTask| t.title == "Messages were left unanswered";
    assert!(!tasks.iter().any(told), "{tasks:?}");
}

#[test]
fn a_job_cut_off_as_it_went_on_is_finished_once() {
    check_stopped_as_it_went_on(true, 0);
}

#[test]
fn a_job_cut_off_as_it_went_on_that_then_fails_is_finished_once() {
    check_stopped_as_it_went_on(true, 1);
}

#[test]
fn a_job_that_failed_before_its_daemon_stopped_is_finished_once() {
    check_stopped_as_it_went_on(false, 0);
}

#[test]
fn a_job_cancelled_after_a_restart_cut_it_off_never_goes_on() {
    let (world, clock, scheduler, left, id) = stopped_as_it_went_on(true);
    left.store(0, Ordering::SeqCst);
    assert!(world.daemon.interrupted_turns().unwrap().is_empty());
    cancel_dinner(&world, &clock);
    scheduler.tick();
    // One left pending would be run by the next daemon.
    let store = world.daemon.arc_store().unwrap();
    let turn = store.turn_attempt(&format!("asks_owed:{id}:0")).unwrap();
    assert_eq!(turn.unwrap().status, ouro_arc::TurnStatus::Completed);
    clock.advance(60 * 60 * 1000);
    scheduler.tick();
    assert!(!world.job_said("dinner").contains("Done with the table."));
}

#[test]
fn a_job_nobody_could_be_asked_about_is_told_so() {
    let (world, clock, scheduler) = waiting_jobs(&["dinner"]);
    // As if the daemon had stopped before it told the chat.
    rusqlite::Connection::open(ouro_arc::bundle_db_path(&world.root))
        .unwrap()
        .execute_batch(
            "PRAGMA foreign_keys = OFF; \
             DELETE FROM side_effect_payloads WHERE idempotency_key LIKE '%ask:%'; \
             DELETE FROM side_effect_journal WHERE idempotency_key LIKE '%ask:%'; \
             DELETE FROM inbound_journal WHERE idempotency_key LIKE '%ask:%';",
        )
        .unwrap();
    clock.advance(16 * 60 * 1000);
    scheduler.tick();
    let job = world.job_said("dinner");
    assert!(job.contains("Nobody was asked in time"), "{job}");
    assert!(job.contains("Done with the table."), "{job}");
}

/// It stays listed for good, so it must not pass for a later request.
#[test]
fn an_old_request_nobody_was_asked_about_leaves_the_next_one_its_turn() {
    let (world, clock, scheduler) = waiting_jobs(&["dinner"]);
    let store = world.daemon.arc_store().unwrap();
    let mut old = store.list_approvals(None).unwrap().remove(0);
    old.id = "from-days-ago".into();
    old.expires_at_ms -= 3 * 24 * 60 * 60 * 1000;
    ouro_core::policy::ApprovalStore::put(&store, &old).unwrap();
    clock.advance(16 * 60 * 1000);
    scheduler.tick();
    let job = world.job_said("dinner");
    assert!(job.contains("Nobody answered in time"), "{job}");
}

#[test]
fn a_request_that_arrived_only_in_part_was_not_asked() {
    let (world, clock) = World::at_send_time();
    let scheduler = jobs_made_in("imessage:ari", &["party"], &world, &clock, Arc::default());
    world.request_is("unknown", ":1");
    world.in_store(
        "INSERT INTO runtime_blobs(key, body) SELECT 'send-check:' || idempotency_key, \
             '{\"detail\": \"\", \"partial\": 1}' \
         FROM side_effect_journal WHERE idempotency_key GLOB 'ask:*:1'",
    );
    scheduler.tick();
    let job = world.job_said("party");
    assert!(job.contains("couldn't be shown whole"), "{job}");
}

/// The daemon died once the job had asked again, before it noted that the first answer was used.
#[test]
fn a_second_yes_counts_after_a_crash_that_left_the_first_question_owed() {
    let (world, _, scheduler) = waiting_jobs(&["twice"]);
    let store = world.daemon.arc_store().unwrap();
    let first = store.list_approvals(None).unwrap()[0].id.clone();
    world.ari_says("approve 101");
    scheduler.tick();
    scheduler.tick();
    world.idle();
    assert!(
        world
            .outbox
            .sent()
            .last()
            .unwrap()
            .1
            .contains(&world.numbered("approve 102"))
    );
    store
        .incr_counter(&format!("asks_owed:{first}"), 1)
        .unwrap();
    scheduler.tick();
    assert_eq!(world.waiting(), 1);
    assert!(world.ari_says("approve 102").contains("[This approved"));
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
    let job = world.job_said("twice");
    assert!(job.ends_with("Done with the table.\n"), "{job}");
    assert!(!job.contains("your turn stopped"), "{job}");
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

    /// How often his chat was given news of the job that has `text` in it, as a message there or
    /// by a reminder.
    fn told_of(&self, text: &str) -> usize {
        let store = self.world.daemon.arc_store().unwrap();
        let tasks = store.list_scheduled_tasks().unwrap();
        let wakes = tasks.iter().filter(|t| t.id.starts_with("wake-"));
        let put_there: usize = rusqlite::Connection::open(ouro_arc::bundle_db_path(
            &self.world.root,
        ))
        .unwrap()
        .query_row(
            "SELECT count(*) FROM inbound_journal WHERE instr(payload, ?1) AND instr(payload, ?2)",
            [ouro_sense_host::relay::BROUGHT, text],
            |row| row.get(0),
        )
        .unwrap();
        wakes.filter(|t| t.prompt.contains(text)).count() + put_there
    }

    fn look(&self, times: usize) {
        for _ in 0..times {
            self.clock.advance(1_000);
            self.scheduler.tick();
            self.world.idle();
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

    fn kept(&self) -> String {
        let store = self.world.daemon.arc_store().unwrap();
        let kept = store.session_history_blob(&format!("scheduled:{}", self.id));
        kept.unwrap().unwrap()
    }

    /// How often the call it asked about ran.
    fn ran(&self) -> usize {
        self.world.ran(&self.id)
    }
}

/// What a job is told while it waits for a yes is read, and the yes still runs what it was for.
#[test]
fn a_yes_is_used_whatever_the_job_was_told_since_it_asked() {
    let job = HandedOff::asked();
    let words = "By the window, if there is one.";
    job.tool("hand_off", &json!({"id": job.id, "say": words}));
    job.look(2);
    job.world.ari_says("approve 101");
    job.look(4);
    let said = job.job_said();
    // What it hears while it works isn't in what a conversation shows.
    let kept = job.kept();
    assert_eq!(job.ran(), 1, "{kept}");
    assert!(kept.contains(words), "{said}");
    assert!(said.contains("Done with the table."), "{said}");
    assert!(!said.contains("didn't run"), "{said}");
    assert_eq!(job.world.waiting(), 0);
    assert_eq!(job.told_of("is over"), 1);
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

/// A turn started in the job's own session answers what it was told, its question stays open, and
/// the answer still settles the call it was about.
#[test]
fn a_turn_beside_an_open_question_does_not_end_the_job() {
    for (answer, ran_it) in [("approve 101", 1), ("deny 101", 0)] {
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
        job.world.ari_says(answer);
        job.look(4);
        // The call it asked about is brought back to the end, where the answer is used.
        let said = job.job_said();
        assert!(said.contains("Done with the table."), "{said}");
        assert_eq!(job.ran(), ran_it, "{said}");
        assert!(!said.contains("too late"), "{said}");
        assert_eq!(job.world.waiting(), 0);
        assert_eq!(job.told_of("It finished"), 1, "{}", job.job_said());
        assert_eq!(job.told_of("is over"), 1);
    }
}

#[test]
fn another_sessions_ambiguous_older_approval_does_not_block_a_jobs_end() {
    let job = HandedOff::asked();
    let mut req = TurnRequest::new(&format!("scheduled:{}", job.id), "How far are you?");
    req.inbound_key = Some("asked-beside".into());
    req.trust = Trust::Family;
    job.world.daemon.run_turn(&req, &SyntheticModel).unwrap();
    let mut other = TurnRequest::new("another-session", "How far are you?");
    other.inbound_key = Some("older-opening".into());
    other.trust = Trust::Family;
    job.world.daemon.run_turn(&other, &SyntheticModel).unwrap();
    other.message = "/tool book {\"for\":\"three\"}".into();
    other.inbound_key = Some("older-question".into());
    assert_eq!(
        job.world
            .daemon
            .run_turn(&other, &SyntheticModel)
            .unwrap()
            .status,
        "awaiting_approval"
    );
    let store = job.world.daemon.arc_store().unwrap();
    let checkpoint = store
        .list_approvals(None)
        .unwrap()
        .into_iter()
        .find(|cp| cp.session_id == other.session)
        .unwrap();
    job.world
        .daemon
        .sense_host()
        .unwrap()
        .put_question(&checkpoint, "Another job", "imessage", "club", false)
        .unwrap();
    job.world.in_store(&format!(
        "UPDATE side_effect_payloads SET payload = json_remove(payload, '$.turn_key') \
         WHERE idempotency_key = 'decisions:ask:{}'",
        checkpoint.id
    ));
    other.inbound_key = Some(format!("asks_owed:{}:0", checkpoint.id));
    assert_eq!(
        job.world
            .daemon
            .run_turn(&other, &SyntheticModel)
            .unwrap()
            .status,
        "awaiting_approval"
    );
    job.world.ari_says("approve 101");
    job.look(6);
    assert_eq!(job.told_of("It finished"), 1, "{}", job.job_said());
}

#[test]
fn another_turns_approval_cannot_hold_back_or_replace_the_jobs_end() {
    for (refused, other_first) in [(false, false), (true, false), (false, true), (true, true)] {
        let job = HandedOff::new(match refused {
            true => "Book the refused table.",
            false => "Book the table.",
        });
        job.look(3);
        assert_eq!(job.questions(), 1);
        let session = format!("scheduled:{}", job.id);
        let mut req = TurnRequest::new(&session, "/tool book {\"for\":\"three\"}");
        req.inbound_key = Some("unrelated-question".into());
        req.trust = Trust::Family;
        let ran = job.world.daemon.run_turn(&req, &SyntheticModel).unwrap();
        assert_eq!(ran.status, "awaiting_approval");
        job.look(2);
        assert_eq!(job.world.waiting(), 2);
        if other_first {
            job.world.ari_says("approve 102");
            job.look(6);
            assert_eq!(
                job.told_of("is over"),
                0,
                "the unrelated turn ended the job"
            );
        }
        job.world.ari_says("approve 101");
        job.look(6);
        let end = match refused {
            true => "the model refused its turn",
            false => "It finished",
        };
        assert_eq!(job.told_of(end), 1, "{}", job.job_said());
        assert_eq!(
            job.world.waiting(),
            usize::from(!other_first),
            "{}",
            job.job_said()
        );
        if !other_first {
            job.world.ari_says("approve 102");
        }
        job.look(6);
        assert_eq!(job.told_of(end), 1, "{}", job.job_said());
        assert_eq!(job.told_of("is over"), 1);
    }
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
    assert_eq!(job.told_of("every try to go on after a request"), 1);
    assert_eq!(job.told_of("may already have run"), 1);
    assert_eq!(job.told_of("is over"), 1);
    let sent = job.world.outbox.sent();
    let direct = |t: &str| t.starts_with("The job that asked");
    assert!(!sent.iter().any(|(_, t)| direct(t)), "{sent:#?}");
}

/// Whoever tells a job something hears all it waits for before it reads that.
#[test]
fn telling_a_job_something_says_what_it_waits_for() {
    for (answer, after) in [
        ("approve 101", "The call they approved runs"),
        ("deny 101", "It has the answer it asked for"),
    ] {
        let job = HandedOff::asked();
        let say = json!({"id": job.id, "say": "By the window."});
        let told = job.tool("hand_off", &say);
        for part in ["It waits for a yes", "doesn't reflect this"] {
            assert!(told.contains(part), "{part} in {told}");
        }
        job.world.ari_says(answer);
        let told = job.tool("hand_off", &say);
        assert!(told.contains(after), "{after} in {told}");
        assert!(!told.contains("waits for a yes"), "{told}");
    }
}

/// A second answer finds the question settled.
#[test]
fn a_late_answer_changes_nothing_that_was_told() {
    for late in ["approve 101", "deny 101"] {
        let job = HandedOff::asked();
        job.clock.advance(16 * 60 * 1000);
        job.look(6);
        let before = job.job_said();
        assert_eq!(job.told_of("is over"), 1, "{before}");
        job.world.ari_says(late);
        job.look(6);
        assert_eq!(job.told_of("is over"), 1);
        assert_eq!(job.job_said(), before);
    }
}

#[test]
fn a_job_whose_approved_call_a_restart_cut_off_is_told_of_once() {
    let job = HandedOff::cut_off();
    for _ in 0..4 {
        job.clock.advance(2 * 60 * 1000);
        job.look(2);
    }
    assert_eq!(job.told_of("is over"), 1, "{}", job.job_said());
    assert_eq!(job.world.waiting(), 0);
}

/// The daemon stopped after the job's last turn was kept and before its answer was settled.
#[test]
fn a_job_that_finished_just_before_a_restart_is_not_started_again() {
    for legacy in [false, true] {
        let job = HandedOff::asked();
        let store = job.world.daemon.arc_store().unwrap();
        let id = store.list_approvals(None).unwrap()[0].id.clone();
        if legacy {
            job.world.in_store(
                "UPDATE side_effect_payloads SET payload = json_remove(payload, '$.turn_key') \
                 WHERE idempotency_key LIKE 'decisions:ask:%'",
            );
        }
        job.world.ari_says("approve 101");
        job.look(4);
        let before = job.job_said();
        store.incr_counter(&format!("asks_owed:{id}"), 1).unwrap();
        for _ in 0..3 {
            job.clock.advance(2 * 60 * 1000);
            job.look(2);
        }
        assert_eq!(job.job_said(), before);
        assert_eq!(job.told_of("It finished"), 1, "{before}");
        assert_eq!(job.told_of("is over"), 1);
    }
}

#[test]
fn a_job_refused_after_a_yes_is_not_started_again_by_a_restart() {
    let refused = Arc::new(AtomicUsize::new(0));
    let mut job = HandedOff::failing("Book the refused table.", Arc::clone(&refused));
    job.look(3);
    let store = job.world.daemon.arc_store().unwrap();
    let id = store.list_approvals(None).unwrap()[0].id.clone();
    job.world.ari_says("approve 101");
    job.look(4);
    assert_eq!(refused.load(Ordering::SeqCst), 1);
    let mut req = TurnRequest::new(&format!("scheduled:{}", job.id), "How far are you?");
    req.inbound_key = Some("unrelated-after-refusal".into());
    req.trust = Trust::Family;
    job.world.daemon.run_turn(&req, &SyntheticModel).unwrap();
    store.incr_counter(&format!("asks_owed:{id}"), 1).unwrap();
    assert!(job.world.daemon.sense_host().unwrap().wait_idle(WAIT));
    assert_eq!(job.told_of("the model refused its turn"), 1);
    job.world.plugin.take().unwrap().shutdown();
    job.world.daemon.sense_host().unwrap().shutdown();
    job.world.daemon.detach_sense_host();
    let daemon = Arc::new(
        Daemon::open(&job.world.root)
            .unwrap()
            .with_clock(job.clock.clone())
            .with_extra_tools(Arc::new(Book)),
    );
    let host = build_sense_host(
        daemon.clone(),
        job.world.model.clone(),
        LaneName::Outward,
        vec![],
    )
    .unwrap();
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(&job.world.root, "imessage").unwrap();
    job.world.plugin = Some(connect(&host, "imessage", &token, job.world.outbox.clone()));
    job.scheduler = ouro_daemon::BackgroundScheduler::new(
        daemon.clone(),
        Arc::new(Booker(refused.clone())),
        ouro_daemon::SchedulerConfig::default(),
    );
    job.world.daemon = daemon;
    for _ in 0..3 {
        job.clock.advance(2 * 60 * 1000);
        job.look(2);
    }
    assert_eq!(refused.load(Ordering::SeqCst), 1, "it started again");
    assert_eq!(job.told_of("the model refused its turn"), 1);
}

/// Books for a request left for Family, then records `end`. Without a yes it only ends.
struct Reviewer {
    end: Value,
    /// What it books.
    what: Value,
    /// Breaks once it has this many results or more.
    breaks_at: AtomicUsize,
    /// How often it was asked to go on with the request.
    asked: AtomicUsize,
    /// How many bookings it was last shown.
    booked: AtomicUsize,
}

impl Reviewer {
    fn new(end: Value, breaks_at: usize) -> Arc<Self> {
        Arc::new(Self {
            end,
            what: json!({"for": "two"}),
            breaks_at: breaks_at.into(),
            asked: 0.into(),
            booked: 0.into(),
        })
    }
}

impl ModelExecutor for Reviewer {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        use ouro_core::{ContentBlock as Block, ModelEvent, StopReason};
        let said: String = request.messages.iter().map(|m| m.text() + "\n").collect();
        let events = |block, stop| {
            let events = [ModelEvent::Block(block), ModelEvent::Stop(stop)];
            Ok(Box::new(events.into_iter().map(Ok)) as ModelStream)
        };
        // Other work may come due while hours pass.
        if !said.contains("started to settle it") {
            return events(Block::text("Nothing."), StopReason::EndTurn);
        }
        self.asked.fetch_add(1, Ordering::SeqCst);
        let (_, id) = said.split_once(r#"{"id":""#).unwrap();
        let id = id.split('"').next().unwrap();
        let blocks = request.messages.iter().flat_map(|m| &m.content);
        let results: Vec<_> = blocks
            .filter(|b| matches!(b, Block::ToolResult { .. }))
            .map(|b| format!("{b:?}"))
            .collect();
        let booked = results.iter().filter(|r| r.contains("booked")).count();
        self.booked.store(booked, Ordering::SeqCst);
        let results = results.len();
        if results >= self.breaks_at.load(Ordering::SeqCst) {
            return Err(ModelError::Invalid("no answer today".into()));
        }
        let mut settle = self.end.clone();
        settle["id"] = json!(id);
        let (block, stop) = match results {
            _ if said.contains("didn't run") => {
                (Block::text("Left it undone."), StopReason::EndTurn)
            }
            0 => (
                Block::tool_use("book-1", "book", self.what.clone()),
                StopReason::ToolUse,
            ),
            1 => (
                Block::tool_use("settle-1", "family_request", settle),
                StopReason::ToolUse,
            ),
            _ => (Block::text("Settled."), StopReason::EndTurn),
        };
        events(block, stop)
    }
}

impl World {
    /// What `family_request` answers a turn of `session`, whole: a turn's own report cuts a long
    /// result short.
    fn family_request(&self, session: &str, trust: Trust, input: Value) -> Value {
        let mut req = TurnRequest::new(session, &format!("/tool family_request {input}"));
        req.trust = trust;
        req.inbound_key = Some(self.next_key("turn"));
        let report = self.daemon.run_turn(&req, &SyntheticModel).unwrap();
        assert!(report.text.contains("tool result: "), "{report:?}");
        let arc = self.daemon.arc_store().unwrap();
        let saved = arc.session_history_blob(session).unwrap().unwrap();
        let saved: Vec<Value> = serde_json::from_str(&saved).unwrap();
        let blocks = saved.iter().rev().filter_map(|m| m["content"].as_array());
        let mut blocks = blocks.flatten();
        let shown = blocks.find(|b| b["type"] == "tool_result").unwrap();
        serde_json::from_str(shown["content"].as_str().unwrap()).unwrap()
    }

    fn request_as_family_reads_it(&self, id: &str) -> Value {
        self.family_request("cli:read", Trust::Family, json!({"id": id}))
    }

    fn state_of_the_request(&self) -> String {
        let listed = self.family_request("cli", Trust::Family, json!({}));
        listed["pending"][0]["state"].as_str().unwrap().into()
    }
}

/// A guest's request whose own turn waits to book, after Ari, the owner, was asked about it.
fn a_review_that_waits() -> (
    World,
    Arc<ouro_core::ManualClock>,
    ouro_daemon::BackgroundScheduler,
    String,
) {
    a_review_by(Reviewer::new(json!({"status": "done"}), usize::MAX))
}

/// A guest's request, left for Ari, and the scheduler that has `reviewer` review it.
fn a_request_left_for_ari(
    reviewer: Arc<Reviewer>,
) -> (
    World,
    Arc<ouro_core::ManualClock>,
    ouro_daemon::BackgroundScheduler,
    String,
) {
    let (world, clock) = World::at_send_time();
    let ari = json!({
        "id": "friend-ari", "name": "Ari", "trustLevel": "family", "kind": "human",
        "externalIds": [
            {"provider": "imessage", "externalId": FAMILY_PHONE},
            {"provider": "local", "externalId": "ari"},
        ],
    });
    write_file(&world.root, "friends/friend-ari.json", &ari.to_string());
    world.ari_says("Hi");
    // The guest wrote last, and still isn't the one who is asked.
    world.inbound("guest", "Could you book a table?");
    let ask = json!({"step": "Book the table", "why": "A guest asked", "evidence": "The chat"});
    let left = world.family_request("imessage:guest", Trust::Friend, ask);
    let scheduler = ouro_daemon::BackgroundScheduler::new(
        Arc::clone(&world.daemon),
        reviewer,
        ouro_daemon::SchedulerConfig::default(),
    );
    let id = left["id"].as_str().unwrap().to_string();
    (world, clock, scheduler, id)
}

/// [`a_review_that_waits`], whose turns are `reviewer`'s.
fn a_review_by(
    reviewer: Arc<Reviewer>,
) -> (
    World,
    Arc<ouro_core::ManualClock>,
    ouro_daemon::BackgroundScheduler,
    String,
) {
    let (world, clock, scheduler, id) = a_request_left_for_ari(reviewer);
    scheduler.tick();
    world.idle();
    let sent = world.outbox.wait_for(3);
    assert!(sent[2..].iter().all(|(to, _)| to == "ari"), "{sent:?}");
    let (_, asked) = sent.last().unwrap();
    assert!(asked.contains("Run `book`"), "{asked}");
    (world, clock, scheduler, id)
}

/// Somebody at Family trust isn't the owner for being that, so nobody is guessed at.
#[test]
fn a_family_review_with_no_owner_on_record_asks_nobody() {
    let (world, _) = World::at_send_time();
    world.ari_says("Hi");
    world.inbound("guest", "Could you book a table?");
    let ask = json!({"step": "Book the table", "why": "A guest asked", "evidence": "The chat"});
    let left = world.family_request("imessage:guest", Trust::Friend, ask);
    let sent = world.outbox.sent().len();
    let scheduler = ouro_daemon::BackgroundScheduler::new(
        Arc::clone(&world.daemon),
        Reviewer::new(json!({"status": "done"}), usize::MAX),
        ouro_daemon::SchedulerConfig::default(),
    );
    for _ in 0..3 {
        scheduler.tick();
    }
    assert_eq!(world.outbox.sent().len(), sent, "{:?}", world.outbox.sent());
    assert_eq!(world.waiting(), 1, "the step waits for `approvals`");
    let shown = world.request_as_family_reads_it(left["id"].as_str().unwrap());
    assert!(shown["owners_chat"].is_null(), "{shown}");
    assert_eq!(shown["asked_in"]["conversation_id"], "guest", "{shown}");
    assert_eq!(shown["status"], "pending", "{shown}");
}

/// With no message kept from a chat, a connected sense can still answer in it, but nothing says
/// that one person reads it.
#[test]
fn a_chat_with_no_message_kept_is_answered_only_if_its_sense_is_connected() {
    let (world, _) = World::at_send_time();
    let ask = json!({"step": "Book the table", "why": "A guest asked", "evidence": "The chat"});
    let left = world.family_request("imessage:newcomer#t1", Trust::Friend, ask.clone());
    assert_eq!(left["answer_coming"], true, "{left}");
    let shown = world.request_as_family_reads_it(left["id"].as_str().unwrap());
    let to = &shown["asked_in"];
    assert_eq!(to["sense"], "imessage", "{to}");
    assert_eq!(to["conversation_id"], "newcomer", "{to}");
    assert_eq!(to["thread"], "t1", "{to}");
    assert!(to["readers"].as_str().unwrap().contains("group"), "{to}");

    let left = world.family_request("glasses:newcomer", Trust::Friend, ask);
    assert_eq!(left["answer_coming"], false, "{left}");
}

#[test]
fn a_family_review_that_needs_a_yes_asks_the_owner_and_goes_on() {
    let (world, _, scheduler, id) = a_review_that_waits();
    scheduler.tick();
    assert_eq!(world.outbox.sent().len(), 3, "asked once");
    // The turn is told both chats by the records, so a question for Ari can't go to the guest.
    let shown = world.request_as_family_reads_it(&id);
    assert_eq!(shown["owners_chat"]["conversation_id"], "ari", "{shown}");
    assert_eq!(shown["asked_in"]["conversation_id"], "guest", "{shown}");
    assert_eq!(
        world.state_of_the_request(),
        "its own turn waits for a person's yes"
    );
    world.ari_says("approve");
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
    let receipt = world.family_request("imessage:guest", Trust::Friend, json!({"id": id}));
    assert_eq!(receipt["status"], "done");
    let guest = world.outbox.sent();
    let guest = guest.iter().filter(|(to, _)| to == "guest").count();
    assert_eq!(guest, 1, "only the reply to what the guest wrote");
}

#[test]
fn a_family_review_shows_the_owner_all_of_it_and_takes_a_yes_from_nobody_else() {
    let what = json!({"for": "nine", "note": party_note()});
    let mut reviewer = Reviewer::new(json!({"status": "done"}), usize::MAX);
    Arc::get_mut(&mut reviewer).unwrap().what = what.clone();
    let (world, _, scheduler, _) = a_review_by(reviewer);
    let sent = world.outbox.sent();
    let (last, parts) = sent[2..].split_last().unwrap();
    assert_eq!(shown_in(parts.iter().map(|(_, text)| text)), what);
    assert!(last.1.contains(&world.numbered("approve 101")), "{last:?}");

    world.request_is("cleared", ":1");
    let shown = world.ari_says("approve 101");
    assert!(shown.contains("approved and denied nothing"), "{shown}");
    world.request_is("receipt", ":1");

    world.inbound("guest", &world.numbered("approve 101"));
    // Her chat has become a group since.
    let in_a_group = InboundParams {
        idempotency_key: world.next_key("inbound"),
        transport: "imessage".into(),
        conversation_id: "ari".into(),
        thread_id: None,
        sender_external_id: FAMILY_PHONE.into(),
        sent_at: 1_000,
        content_blocks: vec![ContentBlock::Text {
            text: world.numbered("approve 101"),
        }],
        attachments: vec![],
        transport_meta: json!({"is_group": true}),
    };
    let plugin = world.plugin.as_ref().unwrap();
    assert!(plugin.send_inbound(&in_a_group).unwrap().accepted);
    assert!(world.daemon.sense_host().unwrap().wait_idle(WAIT));
    scheduler.tick();
    assert_eq!(world.waiting(), 1);

    assert!(world.ari_says("approve 101").contains("[This approved"));
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
}

#[test]
fn a_family_review_can_still_be_asked_about_once_the_owner_writes_in_another_chat() {
    let reviewer = Reviewer::new(json!({"status": "done"}), usize::MAX);
    let (world, _, scheduler, _) = a_request_left_for_ari(reviewer);
    *world.model.brought.lock().unwrap() = Some(Brought::Says("NO_REPLY"));
    scheduler.tick();
    world.idle();
    assert!(world.deliver_from(FAMILY_PHONE, "ari-too", "Hi"));
    world.only_what_comes_now();

    let said = world.asks_from("imessage:ari-too");
    assert!(said.contains("no job waits for a yes"), "{said}");
    let said = world.asks_from("imessage:ari");
    assert!(said.contains("They have the request"), "{said}");
    let sent = world.outbox.sent();
    assert!(sent.iter().all(|(to, _)| to == "ari"), "{sent:?}");
    assert!(world.ari_says("approve 101").contains("[This approved"));
}

#[test]
fn a_family_review_nobody_answers_ends_and_says_so() {
    let (world, clock, scheduler, _) = a_review_that_waits();
    clock.advance(16 * 60 * 1000);
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
    assert_eq!(
        world.state_of_the_request(),
        "its own turn ended without settling it"
    );
}

#[test]
fn a_late_yes_does_nothing_once_another_session_settled_the_request() {
    for mut end in [
        json!({"status": "done"}),
        json!({"status": "declined", "reason": "Not needed"}),
        json!({"status": "waiting", "reason": "Robin has it"}),
    ] {
        let (world, _, scheduler, id) = a_review_that_waits();
        end["id"] = json!(id);
        world.family_request("cli", Trust::Family, end.clone());
        let session = ouro_arc::family_review_task(&id);
        let before = world.job_said(&session);
        let shown = world.ari_says("approve 101");
        assert!(
            shown.contains("settled or put on hold elsewhere"),
            "{shown}"
        );
        world.ari_says("approve");
        scheduler.tick();
        assert_eq!(world.waiting(), 0, "{end}");
        assert_eq!(world.job_said(&session), before, "{end}");
    }
}

#[test]
fn a_review_that_breaks_after_its_yes_goes_on_only_when_nothing_was_recorded() {
    for end in [
        json!({"status": "done"}),
        json!({"status": "declined", "reason": "Not needed"}),
        json!({"status": "waiting", "reason": "Robin has it"}),
    ] {
        let reviewer = Reviewer::new(end.clone(), 2);
        let (world, clock, scheduler, id) = a_review_by(Arc::clone(&reviewer));
        world.ari_says("approve");
        scheduler.tick();
        let shown = json!({"id": id});
        let receipt = world.family_request("imessage:guest", Trust::Friend, shown);
        match end.get("status") {
            Some(s) if s == "waiting" => assert_eq!(receipt["waiting"], end["reason"]),
            status => assert_eq!(receipt.get("status"), status),
        }
        let before = reviewer.asked.load(Ordering::SeqCst);
        reviewer.breaks_at.store(usize::MAX, Ordering::SeqCst);
        for _ in 0..4 {
            clock.advance(2 * 3_600_000);
            scheduler.tick();
        }
        assert_eq!(reviewer.asked.load(Ordering::SeqCst), before, "{end}");
        assert_eq!(world.waiting(), 0, "{end}");
    }

    let reviewer = Reviewer::new(json!({"status": "done"}), 1);
    let (world, clock, scheduler, id) = a_review_by(Arc::clone(&reviewer));
    world.ari_says("approve");
    scheduler.tick();
    reviewer.breaks_at.store(usize::MAX, Ordering::SeqCst);
    for _ in 0..4 {
        clock.advance(2 * 3_600_000);
        scheduler.tick();
    }
    let receipt = world.family_request("imessage:guest", Trust::Friend, json!({"id": id}));
    assert_eq!(receipt["status"], "done");
    assert_eq!(reviewer.booked.load(Ordering::SeqCst), 1);
    let sent = world.outbox.sent();
    let again = sent
        .iter()
        .any(|(_, t)| t.contains(&world.numbered("approve 102")));
    assert!(!again, "{sent:?}");
}

/// The turn that went on after the yes settled the request and then broke.
#[test]
fn a_review_that_breaks_once_it_settled_its_request_leaves_no_turn_to_run_again() {
    let reviewer = Reviewer::new(json!({"status": "done"}), 1);
    let (world, clock, scheduler, id) = a_review_by(Arc::clone(&reviewer));
    world.ari_says("approve");
    scheduler.tick();
    reviewer.breaks_at.store(2, Ordering::SeqCst);
    for _ in 0..4 {
        clock.advance(2 * 3_600_000);
        scheduler.tick();
    }
    let receipt = world.family_request("imessage:guest", Trust::Friend, json!({"id": id}));
    assert_eq!(receipt["status"], "done");
    // One left pending would be run by the next daemon.
    let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(&world.root)).unwrap();
    let states: Vec<String> = db
        .prepare("SELECT status FROM turn_attempts WHERE inbound_key LIKE 'asks_owed:%'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(states, ["completed"]);
}

/// Ari's chat, whose turn does `brought` with the request of the job `dinner`.
fn brought(
    does: Brought,
) -> (
    World,
    Arc<ouro_core::ManualClock>,
    ouro_daemon::BackgroundScheduler,
) {
    let (world, clock) = World::at_send_time();
    *world.model.brought.lock().unwrap() = Some(does);
    let scheduler = jobs_made_in(CHAT, &["dinner"], &world, &clock, Arc::default());
    (world, clock, scheduler)
}

impl World {
    /// What was brought to a chat, each as its turn first read it.
    fn brought(&self) -> Vec<String> {
        let requests = self.model.requests.lock().unwrap();
        let read = requests.iter().filter_map(|r| r.messages.last());
        read.map(ouro_core::Message::text)
            .filter(|text| text.contains("[brought here by your session "))
            .collect()
    }

    fn texts(&self) -> Vec<String> {
        self.outbox.sent().into_iter().map(|s| s.1).collect()
    }

    /// What `ask_for_yes` answers a turn of `session` about the one open request.
    fn asks_from(&self, session: &str) -> String {
        let store = self.daemon.arc_store().unwrap();
        let id = store.list_approvals(None).unwrap()[0].id.clone();
        let call = json!({"request": id});
        let mut req = TurnRequest::new(session, &format!("/tool ask_for_yes {call}"));
        req.inbound_key = Some(self.next_key("asks"));
        req.trust = Trust::Family;
        let ran = self.daemon.run_turn_arc(&req, Arc::new(SyntheticModel));
        ran.unwrap().text
    }
}

#[test]
fn the_chats_turn_asks_in_its_words_with_the_exact_request() {
    let (world, _, scheduler) = brought(Brought::Asks("It's for tonight."));
    let facts = world.brought().join("\n");
    for part in ["Book dinner", "Run `book`", "two", "This was so at"] {
        assert!(facts.contains(part), "{part} in {facts}");
    }
    assert!(
        !facts.contains(&world.numbered("101")),
        "only the request has it: {facts}"
    );
    scheduler.tick();
    world.idle();
    let sent = world.texts();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent[0].contains(&world.numbered("approve 101")), "{sent:?}");
    assert_eq!(sent[1], "It's for tonight.");
}

#[test]
fn a_turn_that_does_not_ask_sends_no_request_and_the_job_ends_without_it() {
    for (does, said) in [
        (
            Brought::Says("Dinner's at eight."),
            &["Dinner's at eight."][..],
        ),
        (Brought::Says("NO_REPLY"), &[]),
    ] {
        let (world, _, scheduler) = brought(does);
        for _ in 0..3 {
            scheduler.tick();
            world.idle();
        }
        assert_eq!(world.texts(), said);
        assert_eq!(world.brought().len(), 1, "told once");
        // The job hears it at once, not when its time is up.
        assert_eq!(world.waiting(), 0);
        let job = world.job_said("dinner");
        assert!(job.contains("without asking anybody"), "{job}");
        assert!(job.contains("Done with the table."), "{job}");
    }
}

#[test]
fn a_job_whose_chats_turn_was_refused_hears_that_nobody_was_asked() {
    let (world, _, scheduler) = brought(Brought::Refuses);
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
    let job = world.job_said("dinner");
    assert!(job.contains("without asking anybody"), "{job}");
}

#[test]
fn a_request_the_chat_did_not_ask_never_goes_out_when_going_on_was_cut_short() {
    let (world, clock, scheduler) = brought(Brought::Says("NO_REPLY"));
    let store = || rusqlite::Connection::open(ouro_arc::bundle_db_path(&world.root)).unwrap();
    // As if the daemon stopped right after it saw that nobody was asked.
    let stops = "CREATE TRIGGER stops BEFORE INSERT ON counters WHEN new.name GLOB 'asks_owed:*' \
                 BEGIN SELECT RAISE(FAIL, 'stopped'); END";
    store().execute_batch(stops).unwrap();
    scheduler.tick();
    assert_eq!(world.waiting(), 1);
    store().execute_batch("DROP TRIGGER stops").unwrap();
    for _ in 0..2 {
        clock.advance(60 * 1000);
        scheduler.tick();
    }
    assert!(world.texts().is_empty(), "{:?}", world.texts());
    assert_eq!(world.waiting(), 0);
    let job = world.job_said("dinner");
    assert!(job.contains("without asking anybody"), "{job}");
}

#[test]
fn a_chat_that_waits_for_a_yes_of_its_own_can_still_ask_for_its_job() {
    let (world, _, scheduler) = brought(Brought::BooksFirst);
    scheduler.tick();
    world.idle();
    assert_eq!(
        world.waiting(),
        2,
        "its own and the job's: {:?}",
        world.texts()
    );
    world.ari_says("approve");
    world.idle();
    let asked = world.texts();
    let asked = asked
        .iter()
        .filter(|t| t.contains("\"Book dinner\" is waiting"));
    assert_eq!(asked.count(), 1, "{:?}", world.texts());
    world.ari_says("approve 101");
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
    assert!(world.job_said("dinner").contains("Done with the table."));
}

#[test]
fn a_chat_whose_turn_was_cut_off_can_still_ask_when_it_goes_on() {
    let (world, _, scheduler) = brought(Brought::Says("NO_REPLY"));
    let store = rusqlite::Connection::open(ouro_arc::bundle_db_path(&world.root)).unwrap();
    // As if the daemon stopped while the chat went on after a yes to a call of its own.
    let turn = |status: &str| {
        let set = "UPDATE turn_attempts SET status = ?1 WHERE inbound_key = \
                   (SELECT idempotency_key FROM inbound_journal WHERE transport = 'imessage' \
                    AND idempotency_key NOT GLOB '*:ask:*' ORDER BY seq LIMIT 1)";
        assert_eq!(store.execute(set, [status]).unwrap(), 1);
    };
    turn("pending");
    scheduler.tick();
    assert_eq!(world.waiting(), 1);
    let said = world.asks_from(CHAT);
    assert!(said.contains("They have the request"), "{said}");
    turn("completed");
    world.ari_says("approve 101");
    scheduler.tick();
    assert!(world.job_said("dinner").contains("Done with the table."));
}

#[test]
fn a_request_brought_while_the_chat_answers_something_else_gets_its_own_turn() {
    let (world, clock) = World::at_send_time();
    assert!(world.deliver_from(FAMILY_PHONE, "ari", &format!("{HOLD} Which bay is it?")));
    world.model.wait_until_held();
    let on_the_request = |sql: &str| -> u64 {
        let store = rusqlite::Connection::open(ouro_arc::bundle_db_path(&world.root)).unwrap();
        let sql = format!("{sql} GLOB 'imessage:imessage:ask:*'");
        store.query_row(&sql, [], |r| r.get(0)).unwrap()
    };
    std::thread::scope(|threads| {
        threads.spawn(|| {
            let end = std::time::Instant::now() + WAIT;
            let brought = "SELECT count(*) FROM inbound_journal WHERE idempotency_key";
            while on_the_request(brought) == 0 && std::time::Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
            }
            world.model.release();
        });
        jobs_made_in(CHAT, &["dinner"], &world, &clock, Arc::default());
    });
    let own = "SELECT coalesce(sum(attempts), 0) FROM turn_attempts WHERE inbound_key";
    assert_eq!(
        on_the_request(own),
        1,
        "a turn that joins another has no attempt"
    );
    assert!(world.texts().iter().any(|t| t.contains("approve ")));
}

#[test]
fn a_later_turn_of_the_chat_can_still_ask() {
    let (world, _, scheduler) = brought(Brought::Says("NO_REPLY"));
    for elsewhere in ["imessage:sam", "scheduled:dinner", "cli:main"] {
        let said = world.asks_from(elsewhere);
        assert!(said.contains("no job waits for a yes"), "{said}");
    }
    assert!(world.texts().is_empty());
    let said = world.asks_from(CHAT);
    assert!(said.contains("They have the request"), "{said}");
    world.asks_from(CHAT);
    let sent = world.texts();
    assert_eq!(sent.len(), 1, "asked once: {sent:?}");
    assert!(world.ari_says("approve 101").contains("[This approved"));
    let said = world.asks_from(CHAT);
    assert!(!said.contains("is an error"), "{said}");
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
}

#[test]
fn a_request_that_cannot_go_out_yet_goes_out_later_and_once() {
    let (world, clock, scheduler) = brought(Brought::Says("NO_REPLY"));
    let host = world.daemon.sense_host().unwrap();
    host.notices().set_paused(true, 1).unwrap();
    let said = world.asks_from(CHAT);
    assert!(said.contains("don't ask again"), "{said}");
    assert!(said.contains("paused"), "{said}");
    assert!(world.texts().is_empty());
    host.notices().set_paused(false, 2).unwrap();
    for _ in 0..2 {
        clock.advance(61_000);
        scheduler.tick();
    }
    let sent = world.texts();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].contains(&world.numbered("approve 101")), "{sent:?}");
}

#[test]
fn a_request_the_chat_refused_is_not_said_to_go_out_later() {
    let (world, _, scheduler) = brought(Brought::Says("NO_REPLY"));
    world.outbox.refuses.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        let said = world.asks_from(CHAT);
        assert!(!said.contains("goes out by itself"), "{said}");
        assert!(said.contains("refused this send"), "{said}");
    }
    scheduler.tick();
    let job = world.job_said("dinner");
    assert!(job.contains("couldn't be shown whole"), "{job}");
}

#[test]
fn a_request_nothing_confirmed_is_not_said_to_have_arrived() {
    let (world, _, scheduler) = brought(Brought::Says("NO_REPLY"));
    world.outbox.unconfirmed.store(true, Ordering::SeqCst);
    let said = world.asks_from(CHAT);
    assert!(said.contains("nothing has confirmed"), "{said}");
    assert!(!said.contains("They have the request"), "{said}");
    scheduler.tick();
    assert_eq!(world.waiting(), 1, "its number still answers it");
    assert!(world.ari_says("approve 101").contains("[This approved"));
}

#[test]
fn a_long_request_with_a_part_nothing_confirmed_never_shows_its_number() {
    let (world, clock) = World::at_send_time();
    assert!(world.deliver_from(FAMILY_PHONE, "ari", "hello"));
    world.only_what_comes_now();
    world.outbox.unconfirmed.store(true, Ordering::SeqCst);
    let scheduler = jobs_made_in(CHAT, &["party"], &world, &clock, Arc::default());
    scheduler.tick();
    world.idle();
    let sent = world.texts();
    assert!(!sent.iter().any(|t| t.contains("approve ")), "{sent:?}");
    assert_eq!(world.waiting(), 0);
    let job = world.job_said("party");
    assert!(job.contains("couldn't be shown whole"), "{job}");
}

/// Its chats outlive the client that opened them, so a request can wait there.
#[test]
fn an_ahp_chat_is_asked_though_no_turn_runs_there() {
    let (world, clock) = World::at_send_time();
    let ari = json!({
        "id": "friend-ari", "name": "Ari", "trustLevel": "family",
        "externalIds": [{"provider": "ahp", "externalId": "ari-desk"}],
    });
    write_file(&world.root, "friends/friend-ari.json", &ari.to_string());
    let host = world.daemon.sense_host().unwrap();
    let (_, token) = ensure_sense_token(&world.root, "ahp").unwrap();
    let plugin = connect(&host, "ahp", &token, Arc::clone(&world.outbox));
    let hello = InboundParams {
        idempotency_key: world.next_key("inbound"),
        transport: "ahp".into(),
        conversation_id: "ahp-chat:/desk".into(),
        thread_id: None,
        sender_external_id: "ari-desk".into(),
        sent_at: 1_000,
        content_blocks: vec![ContentBlock::Text { text: "Hi".into() }],
        attachments: vec![],
        transport_meta: Value::Null,
    };
    assert!(plugin.send_inbound(&hello).unwrap().accepted);
    world.only_what_comes_now();
    let made_by = "ahp:ahp-chat:/desk";
    jobs_made_in(made_by, &["dinner"], &world, &clock, Arc::default());
    let sent = world.texts();
    assert!(
        sent.iter()
            .any(|t| t.contains(&world.numbered("approve 101"))),
        "{sent:?}"
    );
}

#[test]
fn a_chat_whose_last_message_was_in_a_thread_asks_in_the_chat() {
    let (world, clock) = World::at_send_time();
    let plugin = telegram_with_ari(&world);
    let threaded = InboundParams {
        idempotency_key: world.next_key("inbound"),
        transport: "telegram".into(),
        conversation_id: "77".into(),
        thread_id: Some("trip".into()),
        sender_external_id: "7".into(),
        sent_at: 1_000,
        content_blocks: vec![ContentBlock::Text { text: "Hi".into() }],
        attachments: vec![],
        transport_meta: json!({"reply_to": {"message_id": "old"}}),
    };
    assert!(plugin.send_inbound(&threaded).unwrap().accepted);
    world.only_what_comes_now();
    jobs_made_in("telegram:77", &["dinner"], &world, &clock, Arc::default());
    let sent = world.texts();
    assert!(
        sent.iter()
            .any(|t| t.contains(&world.numbered("approve 101"))),
        "{sent:?}"
    );
    let facts: String = rusqlite::Connection::open(ouro_arc::bundle_db_path(&world.root))
        .unwrap()
        .query_row(
            "SELECT payload FROM inbound_journal WHERE idempotency_key LIKE '%ask:%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!facts.contains("\"reply_to\""), "{facts}");
}

#[test]
fn a_group_asks_though_somebody_who_may_not_ask_wrote_last() {
    let (world, clock) = World::at_send_time();
    let pat = json!({
        "id": "friend-pat", "name": "Pat", "trustLevel": "acquaintance",
        "externalIds": [{"provider": "imessage", "externalId": "+15550100004"}],
    });
    write_file(&world.root, "friends/friend-pat.json", &pat.to_string());
    for sender in [FAMILY_PHONE, "+15550100004"] {
        assert!(world.deliver_from(sender, "club", "hello"));
        world.only_what_comes_now();
    }
    jobs_made_in("imessage:club", &["dinner"], &world, &clock, Arc::default());
    let sent = world.texts();
    assert!(
        sent.iter()
            .any(|t| t.contains(&world.numbered("approve 101"))),
        "{sent:?}"
    );
}

#[test]
fn a_turn_no_model_answers_sends_no_request() {
    let (world, _, scheduler) = brought(Brought::Fails);
    for _ in 0..3 {
        scheduler.tick();
        world.idle();
    }
    let sent = world.texts();
    assert!(
        !sent.iter().any(|t| t.contains("Send \"approve ")),
        "{sent:?}"
    );
    // The chat still has it once a model answers again.
    *world.model.brought.lock().unwrap() = None;
    world.asks_from(CHAT);
    assert!(
        world
            .texts()
            .iter()
            .any(|t| t.contains(&world.numbered("approve 101")))
    );
}

#[test]
fn a_chat_nobody_known_wrote_in_gets_no_request() {
    let (world, clock) = World::at_send_time();
    let scheduler = jobs_made_in("telegram:77", &["dinner"], &world, &clock, Arc::default());
    clock.advance(16 * 60 * 1000);
    scheduler.tick();
    assert!(world.texts().is_empty());
    let job = world.job_said("dinner");
    assert!(job.contains("Nobody was asked in time"), "{job}");
}

mod handed_sends;

/// What each job is told to do.
const TASK: &str = "Book the table.";

/// Books a table unless it sees what came of that, then says it is done, and keeps every request.
/// Told "Only look.", it only looks.
#[derive(Default)]
struct Recorder {
    /// What going on with the job meets instead of an answer.
    error: Mutex<Option<ModelError>>,
    /// The size it reports for each request it answers.
    tokens: u64,
    /// How often it asks again after it was told that nobody answered.
    insists: AtomicUsize,
    /// How many tables it books after the first.
    more: usize,
    /// Its turn stops once, after a first step and before it books.
    cut_off: bool,
    asked: Mutex<Vec<ModelRequest>>,
}

impl Recorder {
    fn that_fails(error: ModelError) -> Arc<Self> {
        Arc::new(Self {
            error: Mutex::new(Some(error)),
            ..Self::default()
        })
    }

    fn that_reports(tokens: u64) -> Arc<Self> {
        Arc::new(Self {
            tokens,
            ..Self::default()
        })
    }

    fn times_asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }

    /// Whether each request from the `first` on holds `words`.
    fn saw(&self, first: usize, words: &str) -> bool {
        let asked = self.asked.lock().unwrap();
        assert!(asked.len() > first, "it went on");
        let holds = |m: &ouro_core::Message| m.text().contains(words);
        asked[first..].iter().all(|r| r.messages.iter().any(holds))
    }

    /// How many tables the newest request says were booked.
    fn times_booked(&self) -> usize {
        let asked = self.asked.lock().unwrap();
        let blocks = asked.last().unwrap().messages.iter();
        let booked = blocks.flat_map(|m| &m.content).filter(|b| {
            matches!(b, ouro_core::ContentBlock::ToolResult { .. })
                && serde_json::to_string(b).unwrap().contains("booked")
        });
        booked.count()
    }

    fn knew_its_task(&self) -> bool {
        self.saw(1, TASK)
    }
}

impl ModelExecutor for Recorder {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        use ouro_core::{ContentBlock as Block, ModelEvent, StopReason, Usage};
        if crate::boot::is_still_asked(request) {
            let goes = ModelEvent::Block(Block::text("RUN"));
            let events = [goes, ModelEvent::Stop(StopReason::EndTurn)];
            return Ok(Box::new(events.into_iter().map(Ok)));
        }
        let nth = {
            let mut asked = self.asked.lock().unwrap();
            asked.push(request.clone());
            asked.len()
        };
        let told = request.messages.last().unwrap().text();
        let blocks = request.messages.iter().flat_map(|m| &m.content);
        let booked = blocks.filter(|b| match b {
            Block::ToolResult { tool_use_id, .. } => tool_use_id.starts_with("book-"),
            _ => false,
        });
        let ran = booked.count() > self.more;
        let look = told.contains("Only look.");
        let didnt = told.contains("didn't run");
        let left = |n: usize| n.checked_sub(1);
        let again = didnt
            && (self.insists)
                .try_update(Ordering::SeqCst, Ordering::SeqCst, left)
                .is_ok();
        let books = !look && (again || !(ran || didnt));
        if !look
            && !books
            && let Some(error) = &*self.error.lock().unwrap()
        {
            return Err(error.clone());
        }
        if self.cut_off && nth == 2 {
            return Err(ModelError::Invalid("cut off".into()));
        }
        let usage = ModelEvent::Usage(Usage {
            input_tokens: self.tokens,
            ..Usage::default()
        });
        let (block, stop) = match books {
            true if self.cut_off && nth == 1 => (
                Block::tool_use("step-1", "cancel_scheduled_task", json!({"id": "none"})),
                StopReason::ToolUse,
            ),
            true => (
                Block::tool_use(format!("book-{nth}"), "book", json!({"for": "two"})),
                StopReason::ToolUse,
            ),
            false => (Block::text("Done with the table."), StopReason::EndTurn),
        };
        let events = [usage, ModelEvent::Block(block), ModelEvent::Stop(stop)];
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

impl World {
    /// Ari's chat, where the job `dinner` was made and now waits for a yes to book.
    fn with_dinner(
        model: &Arc<Recorder>,
    ) -> (
        Self,
        Arc<ouro_core::ManualClock>,
        ouro_daemon::BackgroundScheduler,
    ) {
        let (world, clock) = Self::at_send_time();
        world.pauses_heartbeat();
        world.ari_says("Book a table for dinner.");
        let scheduler = jobs_run_by(model.clone(), "imessage:ari", &["dinner"], &world, &clock);
        world.outbox.wait_for(2);
        (world, clock, scheduler)
    }

    /// The heartbeat runs on the same model, and would be counted as the job.
    fn pauses_heartbeat(&self) {
        write_file(
            &self.root,
            "habits/heartbeat.md",
            "---\ncadence: 30m\nstatus: paused\npause_reason: Isolating the scheduled job.\npause_until: permanent\n---\nBeat.\n",
        );
    }

    /// Ari answers, or lets the question's time run out.
    fn answers(&self, clock: &ouro_core::ManualClock, answer: Option<&str>) {
        match answer {
            Some(answer) => {
                self.ari_says(answer);
            }
            None => clock.advance(16 * 60 * 1000),
        }
    }

    /// Each word to the chat that its job stopped.
    fn told_it_stopped(&self) -> Vec<String> {
        let sent = self.outbox.sent().into_iter().map(|(_, text)| text);
        let mut notices: Vec<_> = sent
            .filter(|text| text.contains("stopped before it was done"))
            .collect();
        let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(&self.root)).unwrap();
        let mut rows = db
            .prepare(
                "SELECT payload FROM inbound_journal WHERE idempotency_key LIKE '%:refused:%' \
                      OR idempotency_key LIKE '%ask_stopped:%'",
            )
            .unwrap();
        let refused = rows.query_map([], |row| row.get::<_, String>(0)).unwrap();
        notices.extend(refused.map(|row| row.unwrap()));
        notices
    }

    fn sql(&self, sql: &str) {
        rusqlite::Connection::open(ouro_arc::bundle_db_path(&self.root))
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }

    /// The scheduler of a daemon that starts again.
    fn restarts(&self, model: &Arc<Recorder>) -> ouro_daemon::BackgroundScheduler {
        ouro_daemon::BackgroundScheduler::new(
            Arc::clone(&self.daemon),
            model.clone(),
            ouro_daemon::SchedulerConfig::default(),
        )
    }

    /// Another run of the job `dinner`, which only looks.
    fn looks(&self, model: &Arc<Recorder>) {
        let mut req = TurnRequest::new("scheduled:dinner", "Only look.");
        req.lane = LaneName::Inner;
        req.trust = Trust::Family;
        req.transport = Some("scheduler".into());
        req.inbound_key = Some("scheduled:dinner:look".into());
        let ran = self.daemon.try_run_scheduled_turn_arc(&req, model.clone());
        assert_eq!(ran.unwrap().unwrap().status, "completed");
    }
}

#[test]
fn a_job_whose_model_refuses_says_so_in_its_chat_once() {
    for answer in [Some("approve 101"), Some("deny 101"), None] {
        let model = Recorder::that_fails(ModelError::Refused("safety".into()));
        let (world, clock, scheduler) = World::with_dinner(&model);
        world.answers(&clock, answer);
        for _ in 0..3 {
            scheduler.tick();
            clock.advance(60 * 60 * 1000);
        }
        let told = world.told_it_stopped();
        assert_eq!(told.len(), 1, "after {answer:?}: {told:?}");
        assert!(told[0].contains("was refused"), "{told:?}");
        let may_have_run = told[0].contains("may already have run");
        assert_eq!(may_have_run, answer == Some("approve 101"), "{told:?}");
        assert_eq!(model.times_asked(), 2, "refused once, after {answer:?}");
    }
}

#[test]
fn a_refused_job_isnt_asked_to_go_on_after_a_restart() {
    for answer in [Some("approve 101"), None] {
        let model = Recorder::that_fails(ModelError::Refused("safety".into()));
        let (world, clock, scheduler) = World::with_dinner(&model);
        let store = world.daemon.arc_store().unwrap();
        let id = store.list_approvals(None).unwrap()[0].id.clone();
        world.answers(&clock, answer);
        // The daemon stops once the refusal is saved, before anyone is told of it.
        world.sql(
            "CREATE TRIGGER stop BEFORE INSERT ON inbound_journal \
             WHEN NEW.idempotency_key LIKE '%:refused:%' \
             BEGIN SELECT RAISE(ABORT, 'the daemon stopped'); END",
        );
        scheduler.tick();
        assert_eq!(model.times_asked(), 2);
        world.sql("DROP TRIGGER stop");
        store.incr_counter(&format!("asks_owed:{id}"), 1).unwrap();
        *model.error.lock().unwrap() = None;
        let scheduler = world.restarts(&model);
        for _ in 0..3 {
            scheduler.tick();
            clock.advance(60 * 60 * 1000);
        }
        assert_eq!(model.times_asked(), 2, "asked again after {answer:?}");
        assert_eq!(world.told_it_stopped().len(), 1, "after {answer:?}");
    }
}

#[test]
fn a_refusal_that_couldnt_be_saved_is_never_asked_again() {
    let approved = (
        Some("approve 101"),
        "side_effect_payloads",
        "idempotency_key LIKE 'approval_refusal:%'",
    );
    let silent = (None, "control_flags", "name LIKE 'turn-refused:%'");
    for ((answer, table, saved), restarts) in [
        (approved, false),
        (silent, false),
        (approved, true),
        (silent, true),
    ] {
        let after = format!("after {answer:?}, restarts: {restarts}");
        let model = Recorder::that_fails(ModelError::Refused("safety".into()));
        let (world, clock, mut scheduler) = World::with_dinner(&model);
        world.answers(&clock, answer);
        world.sql(&format!(
            "CREATE TRIGGER disk_full BEFORE INSERT ON {table} WHEN NEW.{saved} \
             BEGIN SELECT RAISE(ABORT, 'the disk is full'); END"
        ));
        scheduler.tick();
        assert_eq!(model.times_asked(), 2);
        world.sql("DROP TRIGGER disk_full");
        *model.error.lock().unwrap() = None;
        if restarts {
            scheduler = world.restarts(&model);
        }
        for _ in 0..3 {
            clock.advance(60 * 60 * 1000);
            scheduler.tick();
        }
        assert_eq!(model.times_asked(), 2, "asked again {after}");
        assert_eq!(world.told_it_stopped().len(), 1, "{after}");
        assert_eq!(world.waiting(), 0);
        // A later run of the job isn't sent what the model refused.
        world.looks(&model);
        let refused = answer.map_or("Nobody answered in time", |_| TASK);
        assert!(!model.saw(2, refused), "{after}");
    }
}

#[test]
fn a_job_refused_after_an_earlier_yes_says_that_call_may_have_run() {
    for last in [Some("deny 102"), None] {
        let model = Arc::new(Recorder {
            error: Mutex::new(Some(ModelError::Refused("safety".into()))),
            more: 1,
            ..Recorder::default()
        });
        let (world, clock, scheduler) = World::with_dinner(&model);
        world.answers(&clock, Some("approve 101"));
        scheduler.tick();
        scheduler.tick();
        assert_eq!(world.waiting(), 1, "it asked for a second table");
        world.idle();
        world.answers(&clock, last);
        scheduler.tick();
        let told = world.told_it_stopped();
        assert_eq!(told.len(), 1, "after {last:?}: {told:?}");
        assert!(told[0].contains(&world.numbered("request 102")), "{told:?}");
        assert!(told[0].contains("may already have run"), "{told:?}");
    }
}

#[test]
fn a_recovered_job_refusal_keeps_its_consumed_guidance_private() {
    for answer in [Some("approve 101"), None] {
        let model = Recorder::that_fails(ModelError::Refused("safety".into()));
        let (world, clock, scheduler) = World::with_dinner(&model);
        let (note, _, _) = world.daemon.outbound_recorder("steer_session").note(
            "scheduled:dinner",
            "helper",
            "private-guidance",
            "PRIVATE_GUIDANCE",
            ouro_core::Clock::now_ms(clock.as_ref()),
        );
        world.answers(&clock, answer);
        world.sql(
            "CREATE TRIGGER disk_full BEFORE INSERT ON control_flags \
             WHEN NEW.name LIKE 'turn-refused:%' \
             BEGIN SELECT RAISE(ABORT, 'the disk is full'); END",
        );
        scheduler.tick();
        assert_eq!(model.times_asked(), 2);
        assert!(model.saw(1, "PRIVATE_GUIDANCE"));
        world.sql("DROP TRIGGER disk_full");
        *model.error.lock().unwrap() = None;
        let scheduler = world.restarts(&model);
        clock.advance(60 * 60 * 1000);
        scheduler.tick();
        let store = world.daemon.arc_store().unwrap();
        assert_eq!(store.refused_steer_read(&note).unwrap(), Some(true));
        world.looks(&model);
        assert!(!model.saw(2, "PRIVATE_GUIDANCE"));
        assert_eq!(world.told_it_stopped().len(), 1);
    }
}

#[test]
fn a_job_in_a_long_session_goes_on_with_its_task() {
    // Over the 160,000 tokens a session is trimmed to.
    let model = Recorder::that_reports(170_000);
    let (world, clock, scheduler) = World::with_dinner(&model);
    world.answers(&clock, None);
    scheduler.tick();
    assert!(model.knew_its_task());
    assert!(world.job_said("dinner").contains("Done with the table."));
}

#[test]
fn a_job_that_asks_again_still_knows_its_task() {
    let model = Arc::new(Recorder {
        tokens: 900_000,
        insists: AtomicUsize::new(1),
        ..Recorder::default()
    });
    let (world, clock, scheduler) = World::with_dinner(&model);
    world.answers(&clock, None);
    scheduler.tick();
    assert_eq!(world.waiting(), 1, "it asked again");
    scheduler.tick();
    world.outbox.wait_for(2);
    clock.advance(16 * 60 * 1000);
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
    assert!(model.knew_its_task());
}

#[test]
fn a_job_cut_off_before_it_asked_still_knows_its_task() {
    let model = Arc::new(Recorder {
        tokens: 900_000,
        cut_off: true,
        ..Recorder::default()
    });
    let (world, clock) = World::at_send_time();
    world.pauses_heartbeat();
    let scheduler = jobs_run_by(model.clone(), "imessage:ari", &[], &world, &clock);
    let due = ouro_core::Clock::now_ms(clock.as_ref()) + 24 * 60 * 60 * 1000;
    world.makes_job("dinner", "imessage:ari", due, None);
    let mut req = TurnRequest::new("scheduled:dinner", TASK);
    req.lane = LaneName::Inner;
    req.trust = Trust::Family;
    req.transport = Some("scheduler".into());
    req.inbound_key = Some("scheduled:dinner:1".into());
    let run = || world.daemon.try_run_scheduled_turn_arc(&req, model.clone());
    assert!(run().is_err(), "it is cut off");
    // As a daemon that starts again leaves a turn it was cut off in.
    world.sql(
        "UPDATE turn_attempts SET status = 'pending' WHERE inbound_key = 'scheduled:dinner:1'",
    );
    assert_eq!(run().unwrap().unwrap().status, "awaiting_approval");
    scheduler.tick();
    world.outbox.wait_for(1);
    world.answers(&clock, None);
    scheduler.tick();
    assert!(model.saw(3, TASK));
}

#[test]
fn a_job_asked_before_an_update_still_knows_its_task() {
    let model = Recorder::that_reports(900_000);
    let (world, clock, scheduler) = World::with_dinner(&model);
    // As the version before saved its question.
    world.sql(
        "UPDATE side_effect_payloads SET payload = json_remove(payload, '$.step') \
         WHERE idempotency_key LIKE 'decisions:ask:%'",
    );
    world.answers(&clock, None);
    scheduler.tick();
    assert!(model.knew_its_task());
}

#[test]
fn a_job_with_no_chat_to_ask_keeps_nothing_for_its_question() {
    let model = Recorder::that_reports(900_000);
    let (world, clock) = World::at_send_time();
    world.pauses_heartbeat();
    jobs_run_by(model.clone(), "cli:main", &["dinner"], &world, &clock);
    assert_eq!(world.waiting(), 1);
    let before = model.times_asked();
    world.looks(&model);
    assert!(!model.saw(before, TASK), "its session is trimmed as any is");
}

#[test]
fn another_run_of_a_job_leaves_it_what_its_approved_call_did() {
    let model = Recorder::that_reports(900_000);
    let (world, clock, scheduler) = World::with_dinner(&model);
    *model.error.lock().unwrap() = Some(ModelError::Invalid("no answer today".into()));
    world.answers(&clock, Some("approve 101"));
    scheduler.tick();
    world.looks(&model);
    *model.error.lock().unwrap() = None;
    for _ in 0..3 {
        clock.advance(60 * 60 * 1000);
        scheduler.tick();
    }
    assert!(model.knew_its_task());
    assert_eq!(model.times_booked(), 1);
    let sent = world.outbox.sent();
    let questions = sent.iter().filter(|(_, t)| t.contains("waiting for a yes"));
    assert_eq!(questions.count(), 1, "it asked to run it twice: {sent:?}");
}

#[test]
fn a_job_that_waits_for_a_yes_isnt_run_again_until_it_has_one() {
    let model = Arc::new(Recorder::default());
    let (world, clock) = World::at_send_time();
    world.pauses_heartbeat();
    let due = ouro_core::Clock::now_ms(clock.as_ref()) - 1_000;
    world.makes_job("dinner", "imessage:ari", due, Some("5m"));
    let scheduler = jobs_run_by(model.clone(), "imessage:ari", &[], &world, &clock);
    world.outbox.wait_for(1);
    clock.advance(6 * 60 * 1000);
    scheduler.tick();
    assert_eq!(model.times_asked(), 1, "its question is still open");
    world.answers(&clock, Some("approve 101"));
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
    assert_eq!(model.times_booked(), 1);
    let before = model.times_asked();
    clock.advance(6 * 60 * 1000);
    scheduler.tick();
    assert!(model.times_asked() > before, "then it runs again");
}

#[test]
fn a_job_cut_off_in_its_approved_call_goes_on_before_it_runs_again() {
    let model = Arc::new(Recorder::default());
    let (world, clock) = World::at_send_time();
    world.pauses_heartbeat();
    let due = ouro_core::Clock::now_ms(clock.as_ref()) - 1_000;
    world.makes_job("dinner", "imessage:ari", due, Some("5m"));
    jobs_run_by(model.clone(), "imessage:ari", &[], &world, &clock);
    world.outbox.wait_for(1);
    world.answers(&clock, Some("approve 101"));
    let store = world.daemon.arc_store().unwrap();
    let id = store.list_approvals(None).unwrap()[0].id.clone();
    // As a daemon that stopped during the call left it, with the next run overdue.
    store.incr_counter(&format!("asks_owed:{id}"), 1).unwrap();
    world.sql(
        r#"UPDATE approvals SET body = json_set(body, '$.stage',
           json('{"stage":"executing","approved":true}'))"#,
    );
    clock.advance(6 * 60 * 1000);
    let scheduler = world.restarts(&model);
    scheduler.tick();
    assert_eq!(world.waiting(), 0);
    assert_eq!(model.times_asked(), 2, "only the job that was cut off ran");
    assert!(world.job_said("dinner").contains("Done with the table."));
    clock.advance(6 * 60 * 1000);
    scheduler.tick();
    assert!(model.times_asked() > 2, "then it runs again");
}

#[test]
fn a_stopped_job_whose_chat_cant_be_told_yet_keeps_no_history() {
    let model = Arc::new(Recorder {
        error: Mutex::new(Some(ModelError::Invalid("no answer today".into()))),
        tokens: 900_000,
        ..Recorder::default()
    });
    let (world, clock, scheduler) = World::with_dinner(&model);
    world.answers(&clock, Some("approve 101"));
    world.sql(
        "CREATE TRIGGER unsent BEFORE INSERT ON inbound_journal \
         WHEN NEW.idempotency_key LIKE '%ask_stopped:%' \
         BEGIN SELECT RAISE(ABORT, 'the sense is off'); END",
    );
    for _ in 0..14 {
        scheduler.tick();
        clock.advance(60 * 60 * 1000);
    }
    assert!(world.told_it_stopped().is_empty());
    let before = model.times_asked();
    world.looks(&model);
    assert!(!model.saw(before, TASK), "its session is trimmed as any is");
    world.sql("DROP TRIGGER unsent");
    let scheduler = world.restarts(&model);
    for _ in 0..3 {
        scheduler.tick();
        clock.advance(60 * 60 * 1000);
    }
    assert_eq!(world.told_it_stopped().len(), 1);
    assert_eq!(model.times_asked(), before + 1, "nobody asked it to go on");
}

#[test]
fn a_job_too_long_for_its_model_keeps_its_task() {
    let model = Recorder::that_fails(ModelError::ContextOverflow("too long".into()));
    let (world, clock, scheduler) = World::with_dinner(&model);
    world.answers(&clock, Some("approve 101"));
    for _ in 0..3 {
        scheduler.tick();
        clock.advance(60 * 60 * 1000);
    }
    assert!(model.knew_its_task());
}
