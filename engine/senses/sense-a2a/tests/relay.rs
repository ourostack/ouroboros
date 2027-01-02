//! Agents with no direct route talk through a relay: each needs only the other's DID and the
//! same relay, and what they send passes the same checks as a direct message.

use crate::delivery::{endpoint, message};
use crate::handoff::Bundle;
pub(crate) use crate::patience::until;
use ouro_sense_sdk::testing::{MockHost, PATIENCE};
use ouro_sense_sdk::{
    AttachmentRef, Frame, HealthStatus, Limits, NullSink, SenseHandler, code, method, now_ms,
};
use sense_a2a::crypto::{FriendsKind, format_iso8601_utc_ms, seal_envelope};
use sense_a2a::handoff::{KeyHandoff, tell_through_relay};
use sense_a2a::seen::MemorySeenLedger;
use sense_a2a::{A2AConfig, A2AIdentity, A2ASense, PeerEndpoint, RelayClient};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct Mailbox {
    auth: String,
    senders: HashSet<String>,
    queue: Vec<Value>,
}

#[derive(Default)]
struct Relayed {
    boxes: HashMap<String, Mailbox>,
    /// Every body a sender left, as the relay saw it.
    seen: String,
    next: u64,
}

/// `friends-relay`, as far as these tests go: it checks each credential the way that one does.
pub(crate) struct FakeRelay {
    pub(crate) url: String,
    state: Arc<Mutex<Relayed>>,
}

pub(crate) const INVITE: &str = "an-invite";

fn serve(
    state: &mut Relayed,
    method: &str,
    path: &[&str],
    bearer: &str,
    body: &Value,
) -> (u16, Value) {
    let owner = |state: &Relayed, did: &str| {
        !bearer.is_empty() && state.boxes.get(did).is_some_and(|b| b.auth == bearer)
    };
    let no = |status, error: &str| (status, json!({"error": error}));
    match (method, path) {
        ("POST", ["register"]) => {
            let did = body["handle"].as_str().unwrap().to_owned();
            let auth = body["inboxAuth"].as_str().unwrap().to_owned();
            assert_eq!(body["did"], did.as_str());
            assert!(auth.len() >= 32);
            match state.boxes.get(&did) {
                Some(b) if b.auth == auth => {}
                Some(_) => return no(409, "handle_taken"),
                None if body["inviteToken"] != INVITE => return no(403, "invite_required"),
                None => {
                    let made = Mailbox {
                        auth,
                        ..Default::default()
                    };
                    state.boxes.insert(did, made);
                }
            }
            (200, json!({"handle": body["handle"], "inboxAuth": "x"}))
        }
        ("PUT", ["inbox", did, "senders"]) if owner(state, did) => {
            let list = body["senders"].as_array().unwrap();
            state.boxes.get_mut(*did).unwrap().senders = list
                .iter()
                .map(|d| d.as_str().unwrap().to_owned())
                .collect();
            (200, json!({"ok": true}))
        }
        ("POST", ["a2a", did]) => {
            let Some(mailbox) = state.boxes.get_mut(*did) else {
                return no(404, "unknown_handle");
            };
            if !mailbox
                .senders
                .contains(&format!("{:x}", Sha256::digest(bearer)))
            {
                return no(403, "bad_send_credential");
            }
            if body.to_string().len() > 1024 * 1024 {
                return no(413, "payload_too_large");
            }
            // What the relay itself checks (friends-relay, src/message.ts).
            let data = &body["parts"][0]["data"];
            if !(body["messageId"].is_string()
                && body["role"] == "agent"
                && body["parts"].as_array().is_some_and(|p| p.len() == 1)
                && body["parts"][0]["kind"] == "data"
                && data["recipientDid"] == *did
                && data["v"].is_number()
                && data["sealed"]["v"].is_number()
                && ["ePk", "n", "ct"]
                    .iter()
                    .all(|k| data["sealed"][k].is_string()))
            {
                return no(400, "malformed_message");
            }
            state.next += 1;
            let id = format!("q{}", state.next);
            mailbox.queue.push(json!({"queueId": id, "message": body}));
            state.seen += &body.to_string();
            (202, json!({"taskId": id, "state": "submitted"}))
        }
        ("GET", ["inbox", did]) if owner(state, did) => {
            (200, json!({"messages": state.boxes[*did].queue}))
        }
        ("POST", ["inbox", did, "ack", id]) if owner(state, did) => {
            let queue = &mut state.boxes.get_mut(*did).unwrap().queue;
            queue.retain(|m| m["queueId"] != *id);
            (200, json!({"acked": true}))
        }
        ("DELETE", ["register", did]) if owner(state, did) => {
            state.boxes.remove(*did);
            (200, json!({"ok": true}))
        }
        _ => no(401, "unauthorized"),
    }
}

impl FakeRelay {
    pub(crate) fn start() -> Self {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let state: Arc<Mutex<Relayed>> = Arc::default();
        let theirs = Arc::clone(&state);
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                let _ = req.as_reader().read_to_string(&mut body);
                let body = serde_json::from_str(&body).unwrap_or(Value::Null);
                let auth = req
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Authorization"));
                let auth = auth.map_or("", |h| h.value.as_str());
                let bearer = auth.strip_prefix("Bearer ").unwrap_or("").to_owned();
                let path = req.url().to_owned();
                let path: Vec<&str> = path.trim_start_matches('/').split('/').collect();
                let method = req.method().to_string();
                let (status, answer) =
                    serve(&mut theirs.lock().unwrap(), &method, &path, &bearer, &body);
                let _ = req.respond(
                    tiny_http::Response::from_string(answer.to_string())
                        .with_status_code(tiny_http::StatusCode(status)),
                );
            }
        });
        Self { url, state }
    }

    /// `me` registered here.
    pub(crate) fn join(&self, me: &A2AIdentity) -> Arc<RelayClient> {
        let client = RelayClient::new(&self.url, me).unwrap();
        client.register(Some(INVITE)).unwrap();
        Arc::new(client)
    }

    pub(crate) fn waiting_for(&self, did: &str) -> usize {
        self.state.lock().unwrap().boxes[did].queue.len()
    }
}

struct Agent {
    host: MockHost,
    sense: A2ASense,
}

/// A sense that listens but tells nobody where, with `peers` and maybe a relay.
fn agent(me: &A2AIdentity, peers: Vec<PeerEndpoint>, relay: Option<Arc<RelayClient>>) -> Agent {
    agent_with(me, peers, relay, |_| {})
}

fn agent_with(
    me: &A2AIdentity,
    peers: Vec<PeerEndpoint>,
    relay: Option<Arc<RelayClient>>,
    more: impl FnOnce(&mut A2AConfig),
) -> Agent {
    let (host, connector) = MockHost::new("tok", Limits::default(), true);
    let mut cfg = A2AConfig::new("agent", "127.0.0.1:0", "");
    cfg.public_url = None;
    cfg.collect_every = Duration::from_millis(20);
    cfg.peers = peers.into_iter().map(|p| (p.peer_did.clone(), p)).collect();
    more(&mut cfg);
    let sense = A2ASense::start(
        cfg,
        "tok",
        me.clone(),
        Arc::new(MemorySeenLedger::default()),
        relay,
        Arc::new(connector),
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    Agent { host, sense }
}

impl Agent {
    fn say(&self, to: &A2AIdentity, key: &str, text: &str) -> Result<String, String> {
        let mut out = message(&to.did, key);
        out.text = text.into();
        let sent = self.sense.handler().outbound(out);
        sent.map(|r| r.external_message_id).map_err(|e| e.message)
    }

    fn heard(&self) -> Value {
        match self.host.next_method(method::INBOUND) {
            Some(Frame::Request { params, .. }) => params,
            other => panic!("expected an inbound message, got {other:?}"),
        }
    }

    fn hears_nothing(&self) {
        let more = self
            .host
            .recv_method(method::INBOUND, Duration::from_millis(200));
        assert!(more.is_none(), "{more:?}");
    }
}

fn named(who: &A2AIdentity, name: &str) -> PeerEndpoint {
    let mut peer = endpoint(&who.did, None);
    peer.name = Some(name.into());
    peer
}

fn file(dir: &std::path::Path, name: &str, mime: &str, bytes: &[u8]) -> AttachmentRef {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    AttachmentRef {
        handle: format!(
            "attachment:outbound:{}",
            &format!("{:x}", Sha256::digest(bytes))[..16]
        ),
        path: Some(path.to_string_lossy().into_owned()),
        name: Some(name.into()),
        mime: mime.into(),
        bytes: bytes.len() as u64,
    }
}

fn picture() -> Vec<u8> {
    use base64::Engine as _;
    // One pixel with a tEXt chunk before IEND to reproduce the reported 380 KiB.
    let mut png = base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
        .unwrap();
    let end = png.split_off(png.len() - 12);
    png.extend(389040_u32.to_be_bytes());
    png.extend(b"tEXtNote\0");
    png.resize(380 * 1024 - 16, b'x');
    png.extend(0x7439_ba83_u32.to_be_bytes());
    png.extend(end);
    png
}

#[test]
fn both_routes_carry_a_picture_and_a_file_as_one_sealed_message_even_without_a_caption() {
    let relay = FakeRelay::start();
    let [a, b] = [(); 2].map(|()| A2AIdentity::generate().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("received");
    let alice = agent(&a, vec![named(&b, "bob")], Some(relay.join(&a)));
    let bob = agent_with(&b, vec![named(&a, "alice")], Some(relay.join(&b)), |cfg| {
        cfg.staging_dir = Some(staging.clone());
    });
    until("bob takes files too", || {
        relay.state.lock().unwrap().boxes[&b.did].senders.len() == 2
    });
    let picture = picture();
    let mut out = message(&b.did, "files");
    out.text.clear();
    out.attachments = vec![
        file(dir.path(), "portrait.png", "image/png", &picture),
        file(dir.path(), "notes.txt", "text/plain", b"only bob sees this"),
    ];
    let receipt = alice.sense.handler().outbound(out.clone()).unwrap();
    assert_eq!(receipt.external_message_id, "relay:files");
    let heard = bob.heard();
    assert_eq!(heard["content_blocks"], json!([]));
    assert_eq!(heard["transport_meta"]["origin"], "relay");
    let files = heard["attachments"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    for (i, bytes) in [picture.as_slice(), b"only bob sees this"]
        .iter()
        .enumerate()
    {
        let received: AttachmentRef = serde_json::from_value(files[i].clone()).unwrap();
        assert!(received.handle.starts_with("attachment:a2a:"));
        assert_eq!(received.name, out.attachments[i].name);
        assert_eq!(received.mime, out.attachments[i].mime);
        let path = std::path::PathBuf::from(received.path.unwrap());
        assert_eq!(path.parent().unwrap(), staging.canonicalize().unwrap());
        assert_eq!(std::fs::read(path).unwrap(), *bytes);
    }
    let seen = relay.state.lock().unwrap().seen.clone();
    assert!(!seen.contains("portrait.png") && !seen.contains("notes.txt"));
    assert!(!heard.to_string().contains("only bob sees this"));
    let url = format!("http://{}/", bob.sense.local_addr().unwrap());
    alice
        .sense
        .handler()
        .register_peer(endpoint(&b.did, Some(&url)));
    let mut direct = out.clone();
    direct.idempotency_key = "again".into();
    direct.text = "Here they are".into();
    assert_eq!(
        alice
            .sense
            .handler()
            .outbound(direct)
            .unwrap()
            .external_message_id,
        "direct:again"
    );
    let direct = bob.heard();
    assert_eq!(direct["transport_meta"]["origin"], "direct");
    assert_eq!(direct["content_blocks"][0]["text"], "Here they are");
    assert_eq!(direct["attachments"], heard["attachments"]);
    assert_eq!(alice.sense.handler().outbound(out).unwrap(), receipt);
    bob.hears_nothing();
    alice.sense.stop();
    bob.sense.stop();
}

#[test]
fn older_peers_get_only_the_caption_and_no_file_is_claimed_on_either_route() {
    let relay = FakeRelay::start();
    let [a, b] = [(); 2].map(|()| A2AIdentity::generate().unwrap());
    // No staging: the old card and the old relay sender list.
    let bob = agent(&b, vec![named(&a, "alice")], Some(relay.join(&b)));
    until("bob takes text", || {
        relay.state.lock().unwrap().boxes[&b.did].senders.len() == 1
    });
    let dir = tempfile::tempdir().unwrap();
    let photo = file(dir.path(), "photo.png", "image/png", &picture());
    let url = format!("http://{}/", bob.sense.local_addr().unwrap());
    for (route, address) in [("direct", Some(url.as_str())), ("relay", None)] {
        let alice = agent(&a, vec![endpoint(&b.did, address)], Some(relay.join(&a)));
        let mut out = message(&b.did, route);
        out.attachments.push(photo.clone());
        let receipt = alice.sense.handler().outbound(out.clone()).unwrap();
        assert!(receipt.external_message_id.starts_with("a2a-text-only:"));
        let heard = bob.heard();
        assert_eq!(heard["content_blocks"][0]["text"], out.text);
        assert_eq!(heard["transport_meta"]["origin"], route);
        assert_eq!(heard["attachments"], json!([]));
        assert_eq!(
            alice.sense.handler().outbound(out.clone()).unwrap(),
            receipt
        );
        out.idempotency_key.push_str("-bare");
        out.text.clear();
        let refusal = alice.sense.handler().outbound(out).unwrap_err();
        assert!(refusal.message.contains("Nothing was sent"), "{refusal:?}");
        bob.hears_nothing();
        alice.sense.stop();
    }
    bob.sense.stop();
}

#[test]
fn files_over_the_combined_limit_never_send_even_the_caption() {
    let relay = FakeRelay::start();
    let [a, b] = [(); 2].map(|()| A2AIdentity::generate().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let bob = agent_with(&b, vec![named(&a, "alice")], Some(relay.join(&b)), |cfg| {
        cfg.staging_dir = Some(dir.path().join("received"));
    });
    let url = format!("http://{}/", bob.sense.local_addr().unwrap());
    let large = file(dir.path(), "large.txt", "text/plain", &vec![42; 512 * 1024]);
    let small = file(dir.path(), "small.txt", "text/plain", b"x");
    for address in [None, Some(url.as_str())] {
        let alice = agent(&a, vec![endpoint(&b.did, address)], Some(relay.join(&a)));
        let mut out = message(&b.did, "over");
        out.attachments = vec![large.clone(), small.clone()];
        let refusal = alice.sense.handler().outbound(out).unwrap_err();
        assert_eq!(refusal.code, code::TERMINAL);
        assert!(refusal.message.contains("512 KiB"), "{refusal:?}");
        let mut out = message(&b.did, "over-with-text");
        out.attachments = vec![large.clone()];
        out.text = "x".repeat(100 * 1024);
        let refusal = alice.sense.handler().outbound(out).unwrap_err();
        assert_eq!(refusal.code, code::TERMINAL);
        assert!(refusal.message.contains("1 MiB"), "{refusal:?}");
        bob.hears_nothing();
        assert!(relay.state.lock().unwrap().seen.is_empty());
        alice.sense.stop();
    }
    bob.sense.stop();
}

#[test]
fn only_a_listed_verified_peer_can_stage_files_and_bad_parts_never_reach_a_turn() {
    let [a, b] = [(); 2].map(|()| A2AIdentity::generate().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("received");
    let bob = agent_with(&b, vec![], None, |cfg| {
        cfg.staging_dir = Some(staging.clone())
    });
    let url = format!("http://{}/", bob.sense.local_addr().unwrap());
    let post = |parts: Value| {
        let plain = json!({"fromAgentId": a.did, "text": "look", "issuedAtMs": now_ms(), "attachments": parts});
        let sealed =
            seal_envelope(&plain, FriendsKind::Message, &a, &b.did, &b.x25519_public).unwrap();
        let rpc = sense_a2a::crypto::message_send_request("test", "message/send", &sealed, &b.did);
        match ureq::post(&url).send_string(&rpc.to_string()) {
            Ok(r) | Err(ureq::Error::Status(_, r)) => r.status(),
            Err(e) => panic!("{e}"),
        }
    };
    let good = json!({"name": "../peer.txt", "mime": "text/plain", "data": "SGk="});
    assert_eq!(post(json!([good])), 403);
    bob.sense.handler().register_peer(named(&a, "alice"));
    assert_eq!(post(json!([good, {"mime":"image/png","data":"?"}])), 400);
    assert_eq!(
        post(json!([{"mime":"text/plain","data":"SGk=","path":"/tmp/untrusted"}])),
        400
    );
    assert!(!staging.exists());
    bob.hears_nothing();
    assert_eq!(post(json!([good])), 200);
    let heard = bob.heard();
    let file = &heard["attachments"][0];
    assert_eq!(file["name"], "peer.txt");
    assert_eq!(
        std::fs::read(file["path"].as_str().unwrap()).unwrap(),
        b"Hi"
    );
    assert!(!dir.path().join("peer.txt").exists());
    bob.sense.stop();
}

#[test]
fn a_missing_card_and_the_old_size_refusal_deliver_the_caption_once() {
    use crate::delivery::{peer, sealed_in};
    let (url, log) = peer(vec![
        (404, "no card"),
        (413, r#"{"error":"payload_too_large"}"#),
        (
            200,
            r#"{"jsonrpc":"2.0","id":$ID,"result":{"status":{"state":"submitted"}}}"#,
        ),
    ]);
    let [a, b] = [(); 2].map(|()| A2AIdentity::generate().unwrap());
    let alice = agent(&a, vec![endpoint(&b.did, Some(&url))], None);
    let dir = tempfile::tempdir().unwrap();
    let mut out = message(&b.did, "big-for-old-peer");
    out.attachments
        .push(file(dir.path(), "photo.png", "image/png", &picture()));
    let receipt = alice.sense.handler().outbound(out.clone()).unwrap();
    assert!(receipt.external_message_id.starts_with("a2a-text-only:"));
    let requests = log.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let sealed = serde_json::from_value(sealed_in(&requests[2]).clone()).unwrap();
    let opened = sense_a2a::open_sealed_envelope(&sealed, &b).unwrap();
    assert_eq!(opened.envelope["text"], out.text);
    assert!(opened.envelope.get("attachments").is_none());
    alice.sense.stop();
}

/// Nothing at the peer's own address took the message, and the relay won't take files from us. The
/// words still go, under the same id.
#[test]
fn a_reply_with_a_file_still_brings_its_text_when_the_relay_takes_no_files() {
    use crate::delivery::{peer, sealed_in};
    for answer in [(404, "not found"), (403, "<html>sign in</html>")] {
        let (url, direct) = peer(vec![(404, "no card"), answer]);
        let (relay_url, relayed) = peer(vec![
            (403, r#"{"error":"bad_send_credential"}"#),
            (202, r#"{"taskId":"q1"}"#),
        ]);
        let [a, b] = [(); 2].map(|()| A2AIdentity::generate().unwrap());
        let handler = sense_a2a::A2AHandler::new(
            a.clone(),
            HashMap::from([(b.did.clone(), endpoint(&b.did, Some(&url)))]),
            Some(Arc::new(RelayClient::new(&relay_url, &a).unwrap())),
            Arc::new(sense_a2a::ShutdownSignal::default()),
            Arc::new(NullSink),
        );
        let dir = tempfile::tempdir().unwrap();
        let mut out = message(&b.did, "with-a-file");
        out.attachments
            .push(file(dir.path(), "note.txt", "text/plain", b"note"));
        let receipt = handler.outbound(out.clone()).unwrap();
        assert_eq!(
            receipt.external_message_id,
            "a2a-text-only:relay:with-a-file"
        );

        let (direct, relayed) = (direct.lock().unwrap(), relayed.lock().unwrap());
        assert_eq!(relayed.len(), 2, "{answer:?}: the text goes once");
        let open = |sealed: &Value| {
            let sealed = serde_json::from_value(sealed.clone()).unwrap();
            sense_a2a::open_sealed_envelope(&sealed, &b)
                .unwrap()
                .envelope
        };
        let whole = open(sealed_in(direct.last().unwrap()));
        let words = open(&relayed[1]["parts"][0]["data"]);
        assert!(whole["attachments"].is_array(), "{whole}");
        assert_eq!(words["text"], out.text);
        assert!(words.get("attachments").is_none(), "{words}");
        assert_eq!(relayed[0]["messageId"], relayed[1]["messageId"]);
    }
}

#[test]
fn a_lost_caption_receipt_does_not_tell_the_sender_nothing_went_out() {
    let (url, log) = crate::delivery::peer(vec![
        (403, r#"{"error":"bad_send_credential"}"#),
        (202, "broken receipt"),
    ]);
    let [a, b] = [(); 2].map(|()| A2AIdentity::generate().unwrap());
    let relay = Arc::new(RelayClient::new(&url, &a).unwrap());
    let handler = sense_a2a::A2AHandler::new(
        a,
        HashMap::from([(b.did.clone(), named(&b, "bob"))]),
        Some(relay),
        Arc::new(sense_a2a::ShutdownSignal::default()),
        Arc::new(NullSink),
    );
    let dir = tempfile::tempdir().unwrap();
    let mut out = message(&b.did, "lost");
    out.attachments
        .push(file(dir.path(), "note.txt", "text/plain", b"note"));
    let err = handler.outbound(out).unwrap_err();
    assert_eq!(log.lock().unwrap().len(), 2);
    assert_eq!(err.data.as_ref().unwrap()["may_have_arrived"], true);
    assert!(err.message.contains("may have been delivered"), "{err:?}");
}

#[test]
fn the_relay_sender_list_preserves_text_when_file_digests_do_not_fit() {
    let relay = FakeRelay::start();
    let me = A2AIdentity::generate().unwrap();
    let inbox = relay.join(&me);
    let peers: Vec<_> = (0..489)
        .map(|_| A2AIdentity::generate().unwrap().did)
        .collect();
    let text = inbox.sender_digests(peers.iter());
    assert!(json!({"senders":text}).to_string().len() <= 64 * 1024);
    assert_eq!(text.len(), peers.len());
    let both = inbox.sender_digests(peers[..488].iter());
    assert_eq!(both.len(), 976);
    assert_eq!(both.intersection(&text).count(), 488);
}

#[test]
fn a_message_through_a_relay_says_how_its_senders_model_is_billed() {
    let relay = FakeRelay::start();
    let (a, b) = (
        A2AIdentity::generate().unwrap(),
        A2AIdentity::generate().unwrap(),
    );
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("agent.json");
    let alice = agent_with(&a, vec![named(&b, "bob")], Some(relay.join(&a)), |cfg| {
        cfg.agent_file = Some(file.clone());
    });
    let bob = agent(&b, vec![named(&a, "alice")], Some(relay.join(&b)));
    let listed = |did: &str| relay.state.lock().unwrap().boxes[did].senders.len() == 1;
    until("both say who may send", || listed(&a.did) && listed(&b.did));

    // The file is read for each message, and only the known words leave.
    for (key, set, told) in [
        ("a-1", "by-use", "by-use"),
        ("a-2", "plan", "plan"),
        ("a-3", "my private note", "unknown"),
    ] {
        let agent = json!({"senses": {"a2a": {"modelBilling": set}}});
        std::fs::write(&file, agent.to_string()).unwrap();
        alice.say(&b, key, "hello").unwrap();
        assert_eq!(bob.heard()["transport_meta"]["modelBilling"], told);
    }
    bob.say(&a, "b-1", "hello").unwrap();
    assert_eq!(alice.heard()["transport_meta"]["modelBilling"], "unknown");

    alice.sense.stop();
    bob.sense.stop();
}

#[test]
fn two_agents_that_never_had_a_direct_route_talk_even_while_one_is_off() {
    let relay = FakeRelay::start();
    let (a, b) = (
        A2AIdentity::generate().unwrap(),
        A2AIdentity::generate().unwrap(),
    );
    let alice = agent(&a, vec![named(&b, "bob")], Some(relay.join(&a)));
    let bob = agent(&b, vec![named(&a, "alice")], Some(relay.join(&b)));
    let listed = |did: &str| relay.state.lock().unwrap().boxes[did].senders.len() == 1;
    until("both say who may send", || listed(&a.did) && listed(&b.did));

    assert_eq!(
        alice.say(&b, "a-1", "the plan is ready").unwrap(),
        "relay:a-1"
    );
    // The relay learns who a message is for, never who wrote it or what it says.
    let seen = relay.state.lock().unwrap().seen.clone();
    assert!(seen.contains(&b.did));
    assert!(!seen.contains("the plan is ready") && !seen.contains(&a.did));
    let heard = bob.heard();
    assert_eq!(heard["conversation_id"], a.did.as_str());
    assert_eq!(heard["content_blocks"][0]["text"], "the plan is ready");
    assert_eq!(heard["transport_meta"]["origin"], "relay");
    assert_eq!(heard["transport_meta"]["peer"], true);
    assert_eq!(bob.say(&a, "b-1", "send it over").unwrap(), "relay:b-1");
    assert_eq!(alice.heard()["content_blocks"][0]["text"], "send it over");

    until("health names the route", || {
        alice.sense.health().protocol_health()
            == (
                HealthStatus::Running,
                Some(format!(
                    "collecting from the relay at {}; bob last talked through it",
                    relay.url
                )),
            )
    });
    until("it is gone from the relay once handled", || {
        relay.waiting_for(&b.did) == 0
    });

    // Sent while Bob is off, it waits for him.
    bob.sense.stop();
    alice.say(&b, "a-2", "one more thing").unwrap();
    assert_eq!(relay.waiting_for(&b.did), 1);
    let bob = agent(&b, vec![named(&a, "alice")], Some(relay.join(&b)));
    assert_eq!(bob.heard()["content_blocks"][0]["text"], "one more thing");
    bob.hears_nothing();

    alice.sense.stop();
    bob.sense.stop();
}

#[test]
fn a_message_that_comes_both_ways_is_handled_once_and_a_direct_route_is_used_when_there_is_one() {
    let relay = FakeRelay::start();
    let (a, b) = (
        A2AIdentity::generate().unwrap(),
        A2AIdentity::generate().unwrap(),
    );
    let bob = agent(&b, vec![named(&a, "alice")], Some(relay.join(&b)));
    let bobs = format!("http://{}/", bob.sense.local_addr().unwrap());
    let alice = |url: &str| {
        let mut peer = named(&b, "bob");
        peer.direct_url = Some(url.into());
        agent(&a, vec![peer], Some(relay.join(&a)))
    };
    let direct = alice(&bobs);
    assert_eq!(direct.say(&b, "k", "hello").unwrap(), "direct:k");
    assert_eq!(bob.heard()["transport_meta"]["origin"], "direct");
    assert_eq!(direct.sense.health().routes["bob"], "direct");

    // The same message again, as a retry that no longer gets through directly.
    until("bob takes alice's messages", || {
        relay.state.lock().unwrap().boxes[&b.did].senders.len() == 1
    });
    let cut_off = alice("http://127.0.0.1:9/");
    assert_eq!(cut_off.say(&b, "k", "hello").unwrap(), "relay:k");
    until("the repeat is taken off the relay", || {
        relay.waiting_for(&b.did) == 0
    });
    bob.hears_nothing();
    for agent in [bob, direct, cut_off] {
        agent.sense.stop();
    }
}

#[test]
fn the_relay_turns_away_a_stranger_and_the_sender_is_told_what_to_fix() {
    let relay = FakeRelay::start();
    let [a, b, off] = [(); 3].map(|()| A2AIdentity::generate().unwrap());
    let bob = agent(&b, vec![], Some(relay.join(&b)));
    let peers = vec![named(&b, "bob"), named(&off, "nobody")];
    let alice = agent(&a, peers, Some(relay.join(&a)));
    let why = alice.say(&b, "k-1", "hello").unwrap_err();
    assert!(
        why.contains("it needs that DID in its own peers file"),
        "{why}"
    );
    let why = alice.say(&off, "k-2", "hello").unwrap_err();
    assert!(why.contains("the peer isn't registered there"), "{why}");
    let refused = alice.sense.handler().outbound(message(&b.did, "k-3"));
    assert_eq!(refused.unwrap_err().code, code::TERMINAL);

    // Once Bob adds her, she gets through without either of them restarting.
    bob.sense.handler().register_peer(named(&a, "alice"));
    until("bob takes alice's messages", || {
        relay.state.lock().unwrap().boxes[&b.did].senders.len() == 1
    });
    alice.say(&b, "k-4", "hello").unwrap();
    assert_eq!(bob.heard()["content_blocks"][0]["text"], "hello");
    alice.sense.stop();
    bob.sense.stop();
}

#[test]
fn health_and_the_probe_say_when_the_relay_does_not_know_the_agent() {
    let relay = FakeRelay::start();
    let me = A2AIdentity::generate().unwrap();
    let stranger = Arc::new(RelayClient::new(&relay.url, &me).unwrap());
    let friend = A2AIdentity::generate().unwrap();
    let lost = agent(&me, vec![named(&friend, "bob")], Some(stranger));
    until("health says so", || {
        let (status, detail) = lost.sense.health().protocol_health();
        status == HealthStatus::Error
            && detail.is_some_and(|d| {
                d.contains("doesn't know this agent") && d.contains("ouro a2a relay join")
            })
    });
    let said = lost.sense.handler().probe().unwrap_err().message;
    assert!(said.contains("doesn't work: it answered 401"), "{said}");

    relay.join(&me);
    until("it recovers once registered", || {
        lost.sense.health().protocol_health().0 == HealthStatus::Running
    });
    // The relay that forgot the agent forgot its peers too, so it is told them again.
    let told = || relay.state.lock().unwrap().boxes[&me.did].senders.len() == 1;
    until("it takes the peer's messages again", told);
    relay.state.lock().unwrap().boxes.remove(&me.did);
    until("it is lost again", || {
        lost.sense.health().protocol_health().0 == HealthStatus::Error
    });
    relay.join(&me);
    until("and told again", told);
    let said = lost.sense.handler().probe().unwrap();
    assert!(
        said.starts_with("this sense has no address of its own"),
        "{said}"
    );
    // An address that doesn't work is no failure while the relay does.
    lost.sense.handler().set_public_url("http://127.0.0.1:9");
    let said = lost.sense.handler().probe().unwrap();
    assert!(said.contains("come through the relay"), "{said}");
    lost.sense.stop();
}

#[test]
fn only_the_agent_that_holds_a_did_can_register_it() {
    let relay = FakeRelay::start();
    let me = A2AIdentity::generate().unwrap();
    let client = RelayClient::new(&relay.url, &me).unwrap();
    assert_eq!(client.register(None).unwrap_err().status, Some(403));
    client.register(Some(INVITE)).unwrap();
    client.register(None).unwrap();
    // One relay can't read the agent's mail on another: what it is shown differs.
    let elsewhere = FakeRelay::start();
    elsewhere.join(&me);
    let auth = |r: &FakeRelay| r.state.lock().unwrap().boxes[&me.did].auth.clone();
    assert_ne!(auth(&relay), auth(&elsewhere));
    assert!(RelayClient::new("http://relay.example", &me).is_err());
}

#[test]
fn an_agent_leaves_a_relay_only_when_nothing_waits_there() {
    let relay = FakeRelay::start();
    let [a, b] = [(); 2].map(|()| A2AIdentity::generate().unwrap());
    let (alice, bob) = (relay.join(&a), relay.join(&b));
    let peers = bob.sender_digests([a.did.clone()].iter());
    bob.set_senders(&peers).unwrap();
    let plain = json!({"fromAgentId": a.did, "text": "hi", "issuedAtMs": now_ms()});
    let sealed = seal_envelope(&plain, FriendsKind::Message, &a, &b.did, &b.x25519_public);
    let sealed = sealed.unwrap();
    alice.send(&b.did, "m", &sealed).unwrap();
    assert!(
        bob.leave(&peers)
            .unwrap_err()
            .contains("messages wait at the relay (1)")
    );
    alice.send(&b.did, "m", &sealed).unwrap();
    for message in bob.waiting().unwrap() {
        bob.remove(&message.queue_id).unwrap();
    }
    bob.leave(&peers).unwrap();
    let gone = alice.send(&b.did, "m", &sealed).unwrap_err();
    assert_eq!(gone.status, Some(404));
    bob.leave(&peers).unwrap();
}

#[test]
fn a_message_from_ahead_of_this_clock_waits_and_holds_up_no_other() {
    let relay = FakeRelay::start();
    let [a, b] = [(); 2].map(|()| A2AIdentity::generate().unwrap());
    let (alice, client) = (relay.join(&a), relay.join(&b));
    client
        .set_senders(&client.sender_digests([a.did.clone()].iter()))
        .unwrap();
    for (text, at) in [("early", now_ms() + 600_000), ("now", now_ms())] {
        let plain = json!({"fromAgentId": a.did, "text": text, "issuedAtMs": at});
        let sealed = seal_envelope(&plain, FriendsKind::Message, &a, &b.did, &b.x25519_public);
        alice.send(&b.did, text, &sealed.unwrap()).unwrap();
    }
    let bob = agent(&b, vec![named(&a, "alice")], Some(client));
    assert_eq!(bob.heard()["content_blocks"][0]["text"], "now");
    until("only the early one is left", || {
        relay.waiting_for(&b.did) == 1
    });
    bob.sense.stop();
}

/// Only the relay connects them, and Bob is off while Alice changes her key.
#[test]
fn a_peer_only_the_relay_reaches_follows_a_key_change() {
    let relay = FakeRelay::start();
    let [old, new, b, stranger] = [(); 4].map(|()| A2AIdentity::generate().unwrap());
    let bundle = Bundle::new(&old.did, "family");
    let bob = || {
        let known = [&old, &new].into_iter().find(|a| bundle.holds(&a.did));
        let files = bundle.files.clone();
        let peers = vec![named(known.unwrap(), "alice")];
        agent_with(&b, peers, Some(relay.join(&b)), |cfg| {
            cfg.peer_files = Some(files);
        })
    };
    let before = bob();
    until("bob takes alice's messages", || {
        relay.state.lock().unwrap().boxes[&b.did].senders.len() == 1
    });
    before.sense.stop();

    let handoffs = [KeyHandoff::sign(
        &old,
        &new,
        &format_iso8601_utc_ms(now_ms()),
    )];
    let peers = [b.did.clone(), stranger.did.clone(), "not a DID".into()];
    let tell = || tell_through_relay(&relay.url, &old, &new, &handoffs, peers.iter()).unwrap();
    let untold = tell();
    assert_eq!(untold.len(), 2);
    assert!(untold[0].0 == stranger.did && untold[0].1.contains("isn't registered there"));
    assert!(untold[1].0 == "not a DID" && untold[1].1.contains("did:key"));
    // The id is new each time: from one made of the DIDs, the relay could check a guess.
    tell();
    let ids: HashSet<_> = {
        let state = relay.state.lock().unwrap();
        let queue = state.boxes[&b.did].queue.iter();
        queue
            .map(|m| m["message"]["messageId"].to_string())
            .collect()
    };
    assert_eq!(ids.len(), 2);
    let seen = relay.state.lock().unwrap().seen.clone();
    assert!(!seen.contains(&old.did) && !seen.contains(&new.did));

    let changed = agent_with(
        &new,
        vec![named(&b, "bob")],
        Some(relay.join(&new)),
        |cfg| {
            cfg.own_handoffs = handoffs.to_vec();
            cfg.tell_again = Duration::from_millis(20);
        },
    );
    assert!(changed.say(&b, "k-1", "too soon").is_err());
    // What Bob can't save stays at the relay until he can.
    let block = bundle.block();
    let bob = bob();
    until("bob tries", || bob.sense.health().rejected_requests > 0);
    assert!(bundle.holds(&old.did) && relay.waiting_for(&b.did) == 2);
    std::fs::remove_dir(block).unwrap();
    until("bob follows", || bundle.holds(&new.did));
    until("bob takes alice's messages from the new key", || {
        changed.say(&b, "k-2", "still me").is_ok()
    });
    let heard = bob.heard();
    assert_eq!(heard["conversation_id"], new.did.as_str());
    assert_eq!(heard["content_blocks"][0]["text"], "still me");
    assert_eq!(heard["transport_meta"]["peer"], true);
    bob.say(&new, "b-1", "hello again").unwrap();
    let heard = changed.heard();
    assert_eq!(heard["content_blocks"][0]["text"], "hello again");
    bob.hears_nothing();
    changed.sense.stop();
    bob.sense.stop();
}
