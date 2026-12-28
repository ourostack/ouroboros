//! An inline reply tells the model what it answers: who wrote the quoted message and what it
//! said, recalled from the host's own journals (or taken from the sense), else only its id.

use crate::common::*;
use ouro_core::exec::Trust;
use ouro_core::telemetry::MemorySink;
use ouro_sense_host::config::{SenseBinding, TransportBinding};
use ouro_sense_host::host::{QUOTE_SNIPPET_CHARS, snippet};
use ouro_sense_host::identity::{GroupChat, Participant};
use ouro_sense_host::media::OutboundFile;
use ouro_sense_host::runner::TurnReply;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::*;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// A sense that numbers what it sends, `sent-1`, `sent-2`, ..., each with a second bubble, `sent-1b`.
#[derive(Default)]
struct Numbered {
    sent: AtomicUsize,
    outbound: Mutex<Vec<OutboundParams>>,
}

impl SenseHandler for Numbered {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.outbound.lock().unwrap().push(p);
        let n = self.sent.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(DeliveryReceipt {
            external_message_id: format!("sent-{n}"),
            delivered_at: 1,
            other_message_ids: vec![format!("sent-{n}b")],
        })
    }
}

struct Chat {
    rig: Rig,
    client: SenseClient,
    seen: Arc<Mutex<Vec<String>>>,
    groups: Arc<Mutex<Vec<Option<GroupChat>>>>,
}

impl Chat {
    /// An iMessage sense whose runner answers `reply` and records each turn's text.
    fn open(reply: &'static str) -> Chat {
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let groups: Arc<Mutex<Vec<Option<GroupChat>>>> = Arc::default();
        let (s, g) = (seen.clone(), groups.clone());
        let rig = rig_with(
            FnRunner::new(move |req, _| {
                s.lock().unwrap().push(req.text.clone());
                g.lock().unwrap().push(req.group.clone());
                TurnReply::Text(reply.into())
            }),
            |cfg| {
                cfg.senses.push(SenseBinding::new(
                    "imessage",
                    "tok-imessage",
                    vec![TransportBinding {
                        transport: "imessage".into(),
                        trust_ceiling: Trust::Family,
                    }],
                    true,
                ));
            },
        );
        let handler = Arc::new(Numbered::default());
        let h = rig.host.clone();
        let connector = move || -> std::io::Result<Connection> {
            let (plugin_end, host_end) = duplex();
            let h = h.clone();
            std::thread::spawn(move || h.serve_connection(host_end));
            Ok(plugin_end)
        };
        let caps = Capabilities {
            media_upload: true,
            ..Capabilities::default()
        };
        let cfg = ClientConfig::new("imessage", "tok-imessage", caps);
        let client = SenseClient::start(
            cfg,
            Arc::new(connector),
            handler,
            Arc::new(MemorySink::default()),
        );
        assert!(client.wait_connected(T));
        Chat {
            rig,
            client,
            seen,
            groups,
        }
    }

    /// Sends one message and waits for its turn.
    fn say(&self, conv: &str, sender: &str, guid: &str, text: &str, meta: Value) {
        let mut p = inbound("imessage", conv, sender, guid, text);
        let mut m = json!({"message_guid": guid});
        if let (Some(m), Some(extra)) = (m.as_object_mut(), meta.as_object()) {
            m.extend(extra.clone());
        }
        p.transport_meta = m;
        self.client.send_inbound(&p).unwrap();
        assert!(self.rig.host.wait_idle(T));
    }

    fn reply(&self, conv: &str, sender: &str, guid: &str, text: &str, to: &str) {
        self.say(
            conv,
            sender,
            guid,
            text,
            json!({"reply_to": {"message_id": to}}),
        );
    }

    fn last(&self) -> String {
        self.seen.lock().unwrap().last().cloned().unwrap()
    }
}

const DM: &str = "iMessage;-;dana";

#[test]
fn a_reply_to_the_agents_message_quotes_it() {
    let chat = Chat::open("Pasta at 7, or tacos?");
    chat.say(DM, "dana-ext", "in-1", "what's for dinner?", json!({}));
    // With its own id, which answers it in the same thread, and whether it is an edit.
    let mut meta = json!({"message_id": "in-2", "reply_to": {"message_id": "sent-1"}});
    chat.say(DM, "dana-ext", "in-2", "tacos!", meta.clone());
    let quoted = "replying to you: \"Pasta at 7, or tacos?\" (message sent-1)]\ntacos!";
    assert_eq!(chat.last(), format!("[message in-2, {quoted}"));
    meta["edited"] = json!(true);
    chat.say(DM, "dana-ext", "in-2-edit", "tacos!", meta);
    assert_eq!(chat.last(), format!("[message in-2, edited, {quoted}"));
    // To a photo in it, or a later part of it.
    chat.reply(DM, "dana-ext", "in-3", "tacos!", "sent-1b");
    assert_eq!(
        chat.last(),
        "[replying to you: \"Pasta at 7, or tacos?\" (message sent-1b)]\ntacos!"
    );
    chat.client.shutdown();
}

#[test]
fn a_reply_to_their_own_message_says_so() {
    let chat = Chat::open("ok");
    chat.say(DM, "dana-ext", "in-1", "what's for\n  dinner?", json!({}));
    chat.reply(DM, "dana-ext", "in-2", "still wondering", "in-1");
    assert_eq!(
        chat.last(),
        "[replying to their own message: \"what's for dinner?\" (message in-1)]\nstill wondering"
    );
    chat.client.shutdown();
}

#[test]
fn in_a_group_the_quoted_author_is_named_from_the_friend_directory() {
    let group = "iMessage;+;chat-group";
    let chat = Chat::open("ok");
    // `stranger-ext` has no friend record, so only Dana's messages start turns.
    chat.say(
        group,
        "stranger-ext",
        "in-1",
        "who's bringing chips?",
        json!({}),
    );
    chat.reply(group, "dana-ext", "in-2", "me", "in-1");
    assert_eq!(
        chat.last(),
        "[replying to someone else: \"who's bringing chips?\" (message in-1)]\nme"
    );
    chat.say(group, "dana-ext", "in-3", "and salsa", json!({}));
    let quoting = json!({"admitted": true, "reply_to": {"message_id": "in-3"}});
    chat.say(group, "guest-ext", "in-4", "great", quoting);
    assert_eq!(
        chat.last(),
        "[replying to dana: \"and salsa\" (message in-3)]\ngreat"
    );
    chat.client.shutdown();
}

/// `arc_query` cuts a long cell for display; the host reads its own rows whole.
#[test]
fn a_reply_to_a_long_message_still_quotes_it() {
    let long: &'static str = "pasta ".repeat(4_000).leak();
    let chat = Chat::open(long);
    chat.say(DM, "dana-ext", "in-1", long, json!({}));
    chat.reply(DM, "dana-ext", "in-2", "yes", "in-1");
    let quoted = "[replying to their own message: \"pasta pasta";
    assert!(chat.last().starts_with(quoted), "{}", chat.last());
    chat.reply(DM, "dana-ext", "in-3", "yes", "sent-1");
    let quoted = "[replying to you: \"pasta pasta";
    assert!(chat.last().starts_with(quoted), "{}", chat.last());
    chat.client.shutdown();
}

#[test]
fn a_message_the_host_never_handled_is_named_by_its_id() {
    let chat = Chat::open("ok");
    chat.reply(DM, "dana-ext", "in-1", "this one", "ghost-1");
    assert_eq!(chat.last(), "[replying to message ghost-1]\nthis one");
    // A message in another conversation is not quoted here.
    chat.say(
        "iMessage;-;other",
        "dana-ext",
        "elsewhere-1",
        "secret",
        json!({}),
    );
    chat.reply(DM, "dana-ext", "in-2", "and this", "elsewhere-1");
    assert_eq!(chat.last(), "[replying to message elsewhere-1]\nand this");
    chat.client.shutdown();
}

#[test]
fn a_quote_the_sense_reports_is_used_as_is() {
    let chat = Chat::open("ok");
    let cases = [
        (
            json!({"message_id": "x-1", "text": "see you at 6", "from_me": true}),
            "[replying to you: \"see you at 6\" (message x-1)]\nyes",
        ),
        (
            json!({"message_id": "x-2", "text": "lunch?", "sender_external_id": "dana-ext"}),
            "[replying to their own message: \"lunch?\" (message x-2)]\nyes",
        ),
        (
            json!({"message_id": "x-3", "text": "anyone?"}),
            "[replying to a message: \"anyone?\" (message x-3)]\nyes",
        ),
        (
            json!({"message_id": 42, "text": "   "}),
            "[replying to message 42]\nyes",
        ),
    ];
    for (n, (reply_to, expected)) in cases.into_iter().enumerate() {
        chat.say(
            DM,
            "dana-ext",
            &format!("in-{n}"),
            "yes",
            json!({"reply_to": reply_to}),
        );
        assert_eq!(chat.last(), expected);
    }
    chat.client.shutdown();
}

#[test]
fn quotes_and_ids_with_quote_marks_are_looked_up_as_data() {
    let conv = "iMessage;-;o'brien@example.test";
    let chat = Chat::open("it's 'fine'");
    chat.say(conv, "dana-ext", "in-'1", "is it?", json!({}));
    chat.reply(conv, "dana-ext", "in-2", "really", "sent-1");
    assert_eq!(
        chat.last(),
        "[replying to you: \"it's 'fine'\" (message sent-1)]\nreally"
    );
    chat.reply(conv, "dana-ext", "in-3", "hmm", "in-'1");
    assert_eq!(
        chat.last(),
        "[replying to their own message: \"is it?\" (message in-'1)]\nhmm"
    );
    assert!(
        !chat
            .rig
            .sink
            .events()
            .iter()
            .any(|e| e.name == "reply_context_unavailable"),
        "every lookup ran"
    );
    chat.client.shutdown();
}

#[test]
fn a_reply_to_a_photo_the_agent_sent_names_the_file() {
    let chat = Chat::open("ok");
    let dir = chat.rig.dir.path().to_path_buf();
    let photo = dir.join("chart.png");
    std::fs::write(&photo, b"\x89PNG\r\n\x1a\nchart").unwrap();
    let file = OutboundFile {
        path: photo.to_string_lossy().into_owned(),
        ..OutboundFile::default()
    };
    let host = &chat.rig.host;
    let media = host.prepare_attachments(&[file]).unwrap();
    let id = host
        .send_proactive_with_attachments("imessage", DM, None, "", &media, "k-photo")
        .unwrap();
    let captioned = host
        .send_proactive_with_attachments("imessage", DM, None, "the trend", &media, "k-caption")
        .unwrap();
    chat.reply(DM, "dana-ext", "in-1", "love it", &id);
    assert_eq!(
        chat.last(),
        "[replying to you: \"[attachment: chart.png]\" (message sent-1)]\nlove it"
    );
    chat.reply(DM, "dana-ext", "in-2", "why down?", &captioned);
    assert_eq!(
        chat.last(),
        "[replying to you: \"the trend [attachment: chart.png]\" (message sent-2)]\nwhy down?"
    );
    chat.client.shutdown();
}

#[test]
fn a_thread_without_reply_to_still_names_the_message() {
    // Turns journaled before senses reported `reply_to` replay with only their thread.
    let chat = Chat::open("ok");
    let mut p = inbound("imessage", DM, "dana-ext", "old-1", "that");
    p.thread_id = Some("root-9".into());
    chat.client.send_inbound(&p).unwrap();
    assert!(chat.rig.host.wait_idle(T));
    assert_eq!(chat.last(), "[replying to message root-9]\nthat");
    chat.client.shutdown();
}

#[test]
fn snippets_are_one_line_and_cut_with_an_ellipsis() {
    assert_eq!(snippet("  a\n\tb  c "), Some("a b c".into()));
    assert_eq!(snippet(" \n "), None);
    let long = "word ".repeat(100);
    let cut = snippet(&long).unwrap();
    assert!(cut.ends_with('\u{2026}'));
    assert!(cut.chars().count() <= QUOTE_SNIPPET_CHARS + 1);
    let exact = "x".repeat(QUOTE_SNIPPET_CHARS);
    assert_eq!(snippet(&exact), Some(exact.clone()));
}

#[test]
fn a_group_message_tells_the_turn_who_is_in_the_chat() {
    let chat = Chat::open("hi all");
    let group = "any;+;group-1";
    let meta = json!({"is_group": true, "chat_name": "Dinner", "participants": ["dana-ext", "+15550102204"]});
    chat.say(group, "dana-ext", "in-1", "hey everyone", meta);
    chat.say(
        DM,
        "dana-ext",
        "in-2",
        "just us",
        json!({"is_group": false}),
    );
    let groups = chat.groups.lock().unwrap().clone();
    assert_eq!(
        groups,
        [
            Some(GroupChat {
                name: Some("Dinner".into()),
                participants: vec![
                    Participant {
                        saved: None,
                        handle: "dana-ext".into(),
                        friend: Some(("dana".into(), "dana".into())),
                    },
                    Participant {
                        saved: None,
                        handle: "+15550102204".into(),
                        friend: None,
                    },
                ],
            }),
            None,
        ]
    );
    chat.client.shutdown();
}
