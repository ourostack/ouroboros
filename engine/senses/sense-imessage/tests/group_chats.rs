#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! A group chat's message names who is in the chat, even when BlueBubbles' webhook leaves its
//! participants out.

use ouro_sense_sdk::{ClientError, InboundAck, InboundParams, NullSink};
use sense_imessage::{
    BlueBubblesApi, BlueBubblesConfig, IMessageHandler, InboundSink, OutboundConfig,
    ShutdownSignal, Webhook, WebhookConfig,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const GROUP: &str = "iMessage;+;chat-family";
const SECRET: &str = "hook-secret";

#[derive(Default)]
struct Sent(Mutex<Vec<InboundParams>>);

impl InboundSink for Sent {
    fn send_inbound(&self, params: &InboundParams) -> Result<InboundAck, ClientError> {
        self.0.lock().unwrap().push(params.clone());
        Ok(InboundAck {
            accepted: true,
            duplicate: false,
            seq: None,
        })
    }
}

/// A BlueBubbles stand-in whose chat lookup answers `participants` (or a 500 when `None`), and
/// the URLs it was asked for.
fn start_bb(participants: Option<Value>) -> (std::net::SocketAddr, Arc<Mutex<Vec<String>>>) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let urls: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = Arc::clone(&urls);
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            seen.lock().unwrap().push(req.url().to_string());
            let (status, body) = match &participants {
                Some(list) => (200, json!({"status": 200, "data": {"participants": list}})),
                None => (
                    500,
                    json!({"status": 500, "error": {"message": "chat lookup broke"}}),
                ),
            };
            let _ = req.respond(
                tiny_http::Response::from_string(body.to_string())
                    .with_status_code(tiny_http::StatusCode(status)),
            );
        }
    });
    (addr, urls)
}

fn webhook(addr: std::net::SocketAddr, sent: &Arc<Sent>) -> Webhook {
    let api = Arc::new(
        BlueBubblesApi::new(BlueBubblesConfig {
            base_url: format!("http://{addr}"),
            password: "bb-pass".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        })
        .unwrap(),
    );
    let handler = Arc::new(IMessageHandler::new(
        Arc::clone(&api),
        OutboundConfig::default(),
        Arc::new(NullSink),
        Arc::new(ShutdownSignal::default()),
    ));
    let staging = std::env::temp_dir().join("sense-imessage-group-chats");
    Webhook::new(
        WebhookConfig {
            secret: SECRET.into(),
            staging_dir: staging,
            max_attachment_bytes: 1024,
        },
        api,
        handler,
        Arc::clone(sent) as Arc<dyn InboundSink>,
        Arc::new(NullSink),
    )
}

fn group_message(guid: &str, chats: Value) -> Vec<u8> {
    json!({
        "type": "new-message",
        "data": {
            "guid": guid,
            "isFromMe": false,
            "chatGuid": GROUP,
            "chats": chats,
            "handle": {"address": "+1 (555) 010-0001"},
            "text": "who's coming saturday?"
        }
    })
    .to_string()
    .into_bytes()
}

fn participants(p: &InboundParams) -> Value {
    p.transport_meta["participants"].clone()
}

#[test]
fn a_group_message_without_participants_asks_bluebubbles_once_per_chat() {
    let (addr, urls) = start_bb(Some(json!([
        {"address": "+1 (555) 010-0001"},
        {"address": "Lee@Example.com"},
        {"address": "+15550100003"}
    ])));
    let sent = Arc::new(Sent::default());
    let hook = webhook(addr, &sent);

    for guid in ["g-1", "g-2"] {
        let reply = hook.handle(Some(SECRET), &group_message(guid, json!([{"guid": GROUP}])));
        assert_eq!(reply.status, 200, "{}", reply.body);
    }

    let sent = sent.0.lock().unwrap();
    assert_eq!(sent.len(), 2);
    for p in sent.iter() {
        assert_eq!(p.transport_meta["is_group"], true);
        assert_eq!(
            participants(p),
            json!(["+15550100001", "lee@example.com", "+15550100003"])
        );
    }
    let urls = urls.lock().unwrap();
    assert_eq!(
        urls.len(),
        1,
        "the second message reuses the list: {urls:?}"
    );
    assert!(
        urls[0].starts_with("/api/v1/chat/iMessage%3B%2B%3Bchat-family?")
            && urls[0].contains("with=participants"),
        "{urls:?}"
    );
}

#[test]
fn participants_the_webhook_already_lists_are_used_as_they_are() {
    let (addr, urls) = start_bb(Some(json!([{"address": "+15550199999"}])));
    let sent = Arc::new(Sent::default());
    let hook = webhook(addr, &sent);

    let chats = json!([{"guid": GROUP, "participants": [
        {"address": "+15550100001"}, {"address": "+15550100002"}
    ]}]);
    assert_eq!(
        hook.handle(Some(SECRET), &group_message("g-3", chats))
            .status,
        200
    );

    assert_eq!(
        participants(&sent.0.lock().unwrap()[0]),
        json!(["+15550100001", "+15550100002"])
    );
    assert!(urls.lock().unwrap().is_empty());
}

#[test]
fn a_failed_participant_lookup_still_delivers_the_message() {
    let (addr, _urls) = start_bb(None);
    let sent = Arc::new(Sent::default());
    let hook = webhook(addr, &sent);

    let reply = hook.handle(
        Some(SECRET),
        &group_message("g-4", json!([{"guid": GROUP}])),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    let sent = sent.0.lock().unwrap();
    assert_eq!(participants(&sent[0]), json!([]));
    assert_eq!(sent[0].content_blocks.len(), 1);
}
