use crate::common::*;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent};
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionResult, ActionStatus, AttachmentRef, ComposedUi, HostMeta,
    MemorySink, OutboundKind, OutboundParams, RpcError, SenseHandler, TakeOverParams, TypingParams,
    TypingState, UiAction, UiFact, UiStyle, code, now_ms,
};
use sense_teams::activity::Account;
use sense_teams::connector::ConversationRef;
use sense_teams::{
    BotApi, Hub, OutboundConfig, ShutdownSignal, StaticToken, TeamsHandler, capabilities,
};
use serde_json::json;
use std::sync::Arc;

const CONV: &str = "19:conv-1@thread.v2";
const CONV_PATH: &str = "/v3/conversations/19%3Aconv-1%40thread.v2/activities";

struct Rig {
    fake: Fake,
    handler: TeamsHandler,
    hub: Arc<Hub>,
    telemetry: Arc<MemorySink>,
}

struct PriorityTurn {
    buffered: bool,
    ending: ouro_sense_host::runner::TurnReply,
    runs: Arc<std::sync::atomic::AtomicUsize>,
    began: std::sync::mpsc::Sender<ouro_core::CancelToken>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl ouro_sense_host::runner::TurnRunner for PriorityTurn {
    fn run(
        &self,
        req: &ouro_sense_host::runner::TurnRequest,
        on_delta: &mut dyn FnMut(&str),
    ) -> ouro_sense_host::runner::TurnReply {
        self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.buffered {
            on_delta("The van ");
            on_delta("comes at noon.");
        } else {
            on_delta("The van comes at noon.");
        }
        self.began.send(req.cancel.clone()).unwrap();
        // Builder, 2026-12-30: the required real 31-second pause needs 60 seconds of test headroom.
        self.release
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(60))
            .unwrap();
        self.ending.clone()
    }

    fn resume(
        &self,
        _: &str,
        _: &ouro_sense_host::runner::ApprovalDecision,
        _: &ouro_core::CancelToken,
    ) -> ouro_sense_host::runner::TurnReply {
        ouro_sense_host::runner::TurnReply::Silent
    }
}

#[test]
fn priority_text_finishes_real_teams_streams_instead_of_crediting_buffered_acks() {
    use ouro_core::Trust;
    use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
    use ouro_sense_host::friends::{ExternalId, FriendRecord, StaticFriends};
    use ouro_sense_host::host::{Host, HostParts};
    use ouro_sense_host::media::MediaPolicy;
    use ouro_sense_host::relay::{Handed, Relayed};
    use ouro_sense_sdk::transport::{Connection, duplex};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    std::thread::scope(|scope| {
        for mode in ["refused", "buffered", "displayed", "unknown"] {
            for explicit in [false, true] {
                for completion in ["text", "silent", "sent", "retired-silent"] {
                    scope.spawn(move || {
                        let buffered = mode == "buffered";
                        // Builder, 2026-12-30: keep the second piece buffered throughout the real 31-second hold.
                        let r = rig_with(OutboundConfig {
                            stream_every_ms: 10_000,
                            stream_stall_ms: 60_000,
                            ..OutboundConfig::default()
                        });
                        if mode == "refused" {
                            r.fake.fail_next_stream(403);
                        }
                        if mode == "unknown" {
                            r.fake.lose_stream_answer();
                        }
                        let dir = tempfile::tempdir().unwrap();
                        let store = ouro_arc::ArcStore::open_bundle(dir.path()).unwrap();
                        let mut config =
                            HostConfig::new("synthetic-agent", MediaPolicy::new(dir.path()));
                        config.settle_ms = 0;
                        config.senses = vec![SenseBinding::new(
                            "teams",
                            "secret",
                            vec![TransportBinding {
                                transport: "teams".into(),
                                trust_ceiling: Trust::Family,
                            }],
                            true,
                        )];
                        let (began, beginning) = std::sync::mpsc::channel();
                        let (release, released) = std::sync::mpsc::channel();
                        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                        let runner = Arc::new(PriorityTurn {
                            buffered,
                            runs: runs.clone(),
                            ending: match completion {
                                "text" => ouro_sense_host::runner::TurnReply::Text(
                                    "The van comes at noon.".into(),
                                ),
                                "sent" => ouro_sense_host::runner::TurnReply::Sent,
                                _ => ouro_sense_host::runner::TurnReply::Silent,
                            },
                            began,
                            release: Mutex::new(released),
                        });
                        let host = Host::new(HostParts {
                            config,
                            store: store.clone(),
                            runner,
                            friends: Arc::new(StaticFriends(vec![FriendRecord {
                                kind: None,
                                admission_state: None,
                                id: "synthetic-person".into(),
                                name: "Synthetic person".into(),
                                trust_level: Trust::Family,
                                external_ids: vec![ExternalId {
                                    provider: "teams".into(),
                                    external_id: "29:user-1".into(),
                                    tenant_id: None,
                                }],
                            }])),
                            clock: Arc::new(ouro_core::SystemClock),
                            telemetry: Arc::new(ouro_core::telemetry::NullSink),
                        });
                        let h = host.clone();
                        let connector = move || -> std::io::Result<Connection> {
                            let (plugin, server) = duplex();
                            let h = h.clone();
                            std::thread::spawn(move || h.serve_connection(server));
                            Ok(plugin)
                        };
                        let handler = Arc::new(r.handler);
                        let connector = Arc::new(connector);
                        let client = ouro_sense_sdk::SenseClient::start(
                            ouro_sense_sdk::ClientConfig::new("teams", "secret", capabilities()),
                            connector.clone(),
                            handler.clone(),
                            Arc::new(ouro_sense_sdk::NullSink),
                        );
                        assert!(client.wait_connected(Duration::from_secs(20)));
                        let incoming = ouro_sense_sdk::InboundParams {
                            idempotency_key: "question".into(),
                            transport: "teams".into(),
                            conversation_id: CONV.into(),
                            thread_id: Some("B".into()),
                            sender_external_id: "29:user-1".into(),
                            sent_at: now_ms(),
                            content_blocks: vec![ouro_sense_sdk::ContentBlock::Text {
                                text: "When is the van?".into(),
                            }],
                            attachments: vec![],
                            transport_meta: json!({"message_id":"question"}),
                        };
                        client.send_inbound(&incoming).unwrap();
                        let token = beginning.recv_timeout(Duration::from_secs(20)).unwrap();
                        if buffered {
                            assert_eq!(r.fake.chat()[0].text, "The van");
                            r.fake.fail_next_stream(403);
                            handler.tick(now_ms() + 10_001);
                            assert_eq!(r.fake.chat()[0].text, "The van");
                        }
                        if mode == "refused" {
                            assert!(r.fake.chat().is_empty());
                        }
                        std::thread::sleep(Duration::from_secs(31));
                        assert!(token.still() >= Duration::from_secs(30));
                        let text = "The van comes at noon.";
                        let answer = Handed {
                            from: "cli:dispatch",
                            text,
                            in_reply_to: explicit.then_some("question"),
                            key: "priority-answer",
                            asked_by: None,
                        };
                        assert_eq!(
                            host.relay("teams", CONV, &answer, Trust::Family),
                            Ok(Relayed::NoRunningTurn)
                        );
                        if completion == "retired-silent" {
                            release.send(()).unwrap();
                            assert!(host.wait_idle(Duration::from_secs(20)));
                        }
                        let at = Instant::now();
                        let result = host.send_proactive_with_receipt(
                            "teams",
                            CONV,
                            answer.in_reply_to,
                            text,
                            &[],
                            answer.key,
                        );
                        assert!(at.elapsed() < Duration::from_secs(5));
                        let record = store.get_side_effect(answer.key).unwrap();
                        assert!(record.is_some(), "{mode}, explicit={explicit}: {result:?}");
                        let record = record.unwrap();
                        if mode == "unknown" {
                            assert!(result.is_err());
                            assert!(record.receipt.is_none());
                        } else {
                            let (id, replayed) = result.unwrap();
                            assert!(!id.is_empty() && !replayed);
                            assert_eq!(record.receipt.unwrap()["external_message_id"], id);
                            assert_eq!(
                                r.fake
                                    .chat()
                                    .iter()
                                    .map(|m| m.text.as_str())
                                    .collect::<Vec<_>>(),
                                [text]
                            );
                        }
                        host.finish_direct_answer("teams", CONV, answer.key);
                        if completion != "retired-silent" {
                            release.send(()).unwrap();
                        }
                        assert!(host.wait_idle(Duration::from_secs(20)));
                        let chat = r.fake.chat();
                        assert_eq!(chat.len(), 1, "{mode}, explicit={explicit}: {chat:?}");
                        assert_eq!(chat[0].text, text);
                        if mode != "unknown" {
                            assert_eq!(
                                store
                                    .turn_attempt("teams:teams:question")
                                    .unwrap()
                                    .unwrap()
                                    .status,
                                ouro_arc::TurnStatus::Completed,
                                "{mode}, {completion}, explicit={explicit}"
                            );
                            assert!(store.owed_settled("teams:teams:question").unwrap());
                        }
                        let replay = host.send_proactive_with_receipt(
                            "teams",
                            CONV,
                            answer.in_reply_to,
                            text,
                            &[],
                            answer.key,
                        );
                        if mode == "unknown" {
                            assert!(replay.is_err());
                            assert!(
                                store
                                    .get_side_effect(answer.key)
                                    .unwrap()
                                    .unwrap()
                                    .receipt
                                    .is_none()
                            );
                        } else {
                            assert!(replay.unwrap().1);
                        }
                        assert_eq!(r.fake.chat().len(), 1);
                        client.shutdown();
                        if mode != "unknown" {
                            let reconnect = ouro_sense_sdk::SenseClient::start(
                                ouro_sense_sdk::ClientConfig::new(
                                    "teams",
                                    "secret",
                                    capabilities(),
                                ),
                                connector.clone(),
                                handler.clone(),
                                Arc::new(ouro_sense_sdk::NullSink),
                            );
                            assert!(reconnect.wait_connected(Duration::from_secs(20)));
                            assert!(reconnect.send_inbound(&incoming).unwrap().duplicate);
                            assert!(host.wait_idle(Duration::from_secs(20)));
                            assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
                            assert_eq!(r.fake.chat().len(), 1);
                            reconnect.shutdown();
                        }
                    });
                }
            }
        }
    });
}

impl Rig {
    fn events(&self, name: &str) -> Vec<TelemetryEvent> {
        self.telemetry
            .events()
            .into_iter()
            .filter(|e| e.name == name)
            .collect()
    }

    /// Feeds the sense one frame of a stream.
    fn feed(&self, kind: OutboundKind, key: &str, sid: &str, text: &str) {
        self.handler
            .outbound(params(kind, key, Some(sid), text))
            .unwrap();
    }

    /// The chat as the person sees it: each message, and whether it is still being written.
    fn chat(&self) -> Vec<(String, bool)> {
        let chat = self.fake.chat().into_iter();
        chat.map(|m| (m.text, m.open)).collect()
    }

    fn puts(&self) -> usize {
        self.fake
            .posts()
            .iter()
            .filter(|p| p.method == "PUT")
            .count()
    }
}

fn handler(hub: &Arc<Hub>, cfg: OutboundConfig, telemetry: &Arc<MemorySink>) -> TeamsHandler {
    TeamsHandler::new(
        Arc::clone(hub),
        Arc::new(BotApi::new(Arc::new(StaticToken("bot-token".into())), true)),
        cfg,
        Arc::clone(telemetry) as Arc<dyn ouro_sense_sdk::TelemetrySink>,
        Arc::new(ShutdownSignal::default()),
    )
}

fn rig(max_chars: usize) -> Rig {
    rig_with(OutboundConfig {
        max_chars,
        ..OutboundConfig::default()
    })
}

fn rig_with(cfg: OutboundConfig) -> Rig {
    let fake = Fake::start();
    let hub = Arc::new(Hub::new());
    hub.remember(
        CONV,
        ConversationRef {
            service_url: fake.url.clone(),
            bot: Account {
                id: "28:bot-1".into(),
                name: Some("Bot".into()),
                aad_object_id: None,
            },
            user: Account {
                id: "29:user-1".into(),
                name: Some("Sam Example".into()),
                aad_object_id: None,
            },
        },
    );
    let telemetry = Arc::new(MemorySink::default());
    let handler = handler(&hub, cfg, &telemetry);
    Rig {
        fake,
        handler,
        hub,
        telemetry,
    }
}

fn attachment(handle: &str, name: Option<&str>, mime: &str, bytes: u64) -> AttachmentRef {
    AttachmentRef {
        handle: handle.into(),
        mime: mime.into(),
        bytes,
        name: name.map(Into::into),
        path: None,
    }
}

fn params(kind: OutboundKind, key: &str, stream: Option<&str>, text: &str) -> OutboundParams {
    OutboundParams {
        asked_by: None,
        in_reply_to: None,
        meta: HostMeta {
            nonce: "n".into(),
            seq: 1,
        },
        idempotency_key: key.into(),
        transport: "teams".into(),
        conversation_id: CONV.into(),
        thread_id: None,
        kind,
        stream_id: stream.map(Into::into),
        text: text.into(),
        composed_ui: None,
        attachments: vec![],
    }
}

fn msg(key: &str, text: &str) -> OutboundParams {
    params(OutboundKind::Message, key, None, text)
}

fn err_of(r: Result<ouro_sense_sdk::DeliveryReceipt, RpcError>) -> RpcError {
    r.unwrap_err()
}

#[test]
fn capabilities_are_declared_honestly() {
    let c = capabilities();
    assert!(c.threading && c.typing && c.streaming_edits && c.composed_ui && c.media_upload);
    assert!(!c.reactions && !c.voice_realtime);
}

#[test]
fn long_text_is_chunked_and_posted_in_order_with_bot_token() {
    let r = rig(100);
    let words: Vec<String> = (0..60).map(|i| format!("word{i}")).collect();
    let receipt = r.handler.outbound(msg("k1", &words.join(" "))).unwrap();
    assert_eq!(receipt.external_message_id, "m1");
    let posts = r.fake.posts();
    assert!(posts.len() >= 3, "got {}", posts.len());
    let rejoined: Vec<String> = posts
        .iter()
        .map(|p| {
            assert_eq!(p.method, "POST");
            assert_eq!(p.path, CONV_PATH);
            assert_eq!(p.auth.as_deref(), Some("Bearer bot-token"));
            assert_eq!(p.body["type"], "message");
            assert_eq!(p.body["from"]["id"], "28:bot-1");
            assert_eq!(p.body["recipient"]["id"], "29:user-1");
            let t = p.body["text"].as_str().unwrap().to_string();
            assert!(t.chars().count() <= 100);
            t
        })
        .collect();
    assert_eq!(rejoined.join(" "), words.join(" "));
}

#[test]
fn tables_are_flattened_for_mobile() {
    let r = rig(4000);
    r.handler
        .outbound(msg("k1", "| a | b |\n|---|---|\n| 1 | 2 |"))
        .unwrap();
    assert_eq!(r.fake.posts()[0].body["text"], "- a: 1, b: 2");
}

// The full Markdown shape observed as a native smile in a Teams bot message.
const SMILE: &str = r#"<span itemscope itemtype="http://schema.skype.com/Emoji" itemid="smile"><img itemid="smile" itemtype="http://schema.skype.com/Emoji" alt="🙂" title="Smile" src="https://statics.teams.cdn.office.net/evergreen-assets/personal-expressions/v2/assets/emoticons/smile/default/20_f.png" width="20" height="20"></span>"#;

#[test]
fn native_emoji_reach_the_connector_on_posts_and_edits() {
    let r = rig(4000);
    r.handler.outbound(msg("one", "Thanks 🙂")).unwrap();
    r.feed(OutboundKind::StreamStart, "start", "s", "Hi 🙂 the");
    r.feed(OutboundKind::StreamFinal, "final", "s", "Hi 🙂 there");
    for post in r.fake.posts() {
        assert_eq!(post.body["textFormat"], "markdown");
    }
    assert_eq!(
        r.chat(),
        [
            (format!("Thanks {SMILE}"), false),
            (format!("Hi {SMILE} there"), false)
        ]
    );
}

#[test]
fn native_emoji_keep_the_exact_character_or_the_whole_unknown_sequence() {
    let r = rig(4000);
    let unknown = "🇵🇹👨‍👩‍👧‍👦🙂‍🛸👍🏽‍🚀✌︎ © 2026 Example™";
    r.handler
        .outbound(msg("k", &format!("🙂❤️👋🏻👍🏽👩🏿‍💻👏 {unknown}")))
        .unwrap();
    let posts = r.fake.posts();
    let text = posts[0].body["text"].as_str().unwrap();
    assert_eq!(text.matches("<img ").count(), 6, "{text}");
    for (alt, id, asset) in [
        ("🙂", "smile", "smile/default/20_f.png"),
        ("❤️", "heart", "heart/default/20_f.png"),
        (
            "👋🏻",
            "1f44b_wavinghand-tone1",
            "1f44b_wavinghand/default/20_f_s2.png",
        ),
        ("👍🏽", "yes-tone3", "yes/default/20_f_s4.png"),
        (
            "👩🏿‍💻",
            "womandeveloper-tone5",
            "womandeveloper/default/20_f_s6.png",
        ),
        ("👏", "clap", "clap/default/20_f.png"),
    ] {
        let tag = text
            .split("</span>")
            .find(|s| s.contains(&format!("alt=\"{alt}\"")))
            .unwrap();
        assert_eq!(tag.matches(&format!("itemid=\"{id}\"")).count(), 2);
        assert!(tag.contains(asset), "{tag}");
    }
    assert!(text.ends_with(unknown), "{text}");
}

#[test]
fn native_emoji_leave_literals_links_and_hand_written_markup_alone() {
    use sense_teams::chunk_teams_markdown;
    let link = "[🙂](https://example.test/🙂)";
    assert_eq!(
        chunk_teams_markdown(&format!("{link}🙂"), 4000, 24_000),
        [format!("{link}{SMILE}")]
    );
    for literal in [
        "`🙂` and `` `🙂` ``",
        "```rs\nlet s = \"🙂\";\n```",
        "~~~\n🙂\n~~~",
        "> ```\n> 🙂\n> ```",
        "example:\n\n    print('🙂')",
        "[🙂](https://example.test/🙂(a) \"🙂\")",
        "![🙂](file/🙂)",
        "[🙂][guide]\n\n[guide]: https://example.test/🙂",
        "(https://example.test/🙂) <https://example.test/🙂> www.example.test/🙂",
        "<a href='https://example.test/🙂'>🙂</a> <code>🙂</code>",
        SMILE,
    ] {
        let input = format!("{literal}\n\nReply 🙂");
        let expected = format!("{literal}\n\nReply {SMILE}");
        assert_eq!(chunk_teams_markdown(&input, 4000, 24_000), [expected]);
    }
}

#[test]
fn native_emoji_count_towards_both_budgets_and_never_split_a_tag() {
    use sense_teams::chunk_teams_markdown;
    for (chars, bytes) in [
        (4000, 24_000),
        (4000, SMILE.len()),
        (SMILE.chars().count(), 24_000),
    ] {
        let chunks = chunk_teams_markdown(&format!("{}{}", "🙂".repeat(35), SMILE), chars, bytes);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.len() <= bytes && chunk.chars().count() <= chars);
            assert!(
                !chunk.is_empty() && chunk.replace(SMILE, "").is_empty(),
                "{chunk}"
            );
        }
        assert_eq!(chunks.concat(), SMILE.repeat(36));
    }
    assert_eq!(chunk_teams_markdown("🙂🙂", 100, 120), ["🙂🙂"]);
    assert_eq!(
        chunk_teams_markdown("🙂 🙂", SMILE.chars().count(), 24_000),
        [SMILE, SMILE]
    );
    assert_eq!(chunk_teams_markdown(SMILE, 100, 120), ["🙂"]);
    let image = SMILE
        .split_once('>')
        .unwrap()
        .1
        .strip_suffix("</span>")
        .unwrap();
    assert_eq!(chunk_teams_markdown(image, 100, 120), ["🙂"]);
    let url = "https://example.test/🙂";
    assert_eq!(
        chunk_teams_markdown(&format!("{url}{SMILE}"), SMILE.chars().count(), 24_000),
        [url, SMILE]
    );
    let code = format!("```rs\n{}\n```\n🙂🙂", "x".repeat(500));
    let pieces = chunk_teams_markdown(&code, 400, 24_000);
    assert_eq!(
        pieces
            .iter()
            .map(|c| c.matches(SMILE).count())
            .sum::<usize>(),
        2
    );
    assert!(pieces.iter().all(|c| c.chars().count() <= 400));
    let code = "```\nhttps://example.test/1234567\n```";
    assert!(
        chunk_teams_markdown(code, 32, 32)
            .iter()
            .all(|c| c.len() <= 32)
    );
}

/// Its pictures would split it at `max_chars`, taking back rows already on screen.
#[test]
fn a_streamed_checklist_stays_one_message_with_every_picture_whole() {
    let r = rig(4000);
    let rows = (1..=15)
        .map(|i| format!("- ✅ Task {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    r.feed(OutboundKind::StreamStart, "start", "list", "- ✅ Task 1");
    r.feed(OutboundKind::StreamFinal, "end", "list", &rows);
    let chat = r.chat();
    assert_eq!(chat.len(), 1);
    assert_eq!(chat[0].0.matches("alt=\"✅\"").count(), 15);
    assert_eq!(chat[0].0.matches("</span> Task").count(), 15);
    assert_eq!(r.puts(), 0);
}

#[test]
fn a_chat_message_answers_only_what_the_agent_names_and_a_channel_post_stays_in_its_thread() {
    let r = rig(4000);
    r.handler.outbound(msg("k1", "ok")).unwrap();
    let mut answering = msg("k2", "ok");
    answering.in_reply_to = Some("inbound-1".into());
    r.handler.outbound(answering).unwrap();
    let mut threaded = msg("k3", "ok");
    threaded.thread_id = Some("root-7".into());
    threaded.in_reply_to = Some("elsewhere".into());
    r.handler.outbound(threaded).unwrap();
    let posts = r.fake.posts();
    assert_eq!(posts[0].path, CONV_PATH);
    assert!(posts[0].body.get("replyToId").is_none());
    assert_eq!(posts[1].path, format!("{CONV_PATH}/inbound-1"));
    assert_eq!(posts[1].body["replyToId"], "inbound-1");
    assert_eq!(posts[2].path, format!("{CONV_PATH}/root-7"));
    assert_eq!(posts[2].body["replyToId"], "root-7");
}

#[test]
fn composed_ui_becomes_an_adaptive_card_with_text_fallback() {
    let r = rig(4000);
    let mut p = msg("k1", "ignored when a card is present");
    p.composed_ui = Some(ComposedUi {
        title: "Run the deploy?".into(),
        body: "Production, region one.".into(),
        facts: vec![UiFact {
            label: "Target".into(),
            value: "prod".into(),
        }],
        actions: vec![
            UiAction {
                id: "approve".into(),
                label: "Approve".into(),
                style: UiStyle::Primary,
                approval_digest: Some("dg1".into()),
            },
            UiAction {
                id: "deny".into(),
                label: "Deny".into(),
                style: UiStyle::Destructive,
                approval_digest: Some("dg1".into()),
            },
        ],
    });
    r.handler.outbound(p).unwrap();
    let body = &r.fake.posts()[0].body;
    // The card stands alone, with a one-line `summary` of it.
    assert_eq!(body["text"], "");
    assert_eq!(body["summary"], "Run the deploy?: Production, region one.");
    let att = &body["attachments"][0];
    assert_eq!(
        att["contentType"],
        "application/vnd.microsoft.card.adaptive"
    );
    let card = &att["content"];
    assert_eq!(card["type"], "AdaptiveCard");
    assert_eq!(card["version"], "1.5");
    let fallback = card["fallbackText"].as_str().unwrap();
    assert!(
        fallback.contains("Run the deploy?")
            && fallback.contains("1. Approve")
            && fallback.contains("2. Deny")
    );
    assert_eq!(card["body"][0]["type"], "TextBlock");
    assert_eq!(card["body"][0]["text"], "Run the deploy?");
    assert_eq!(card["body"][2]["type"], "FactSet");
    assert_eq!(
        card["body"][2]["facts"][0],
        json!({"title": "Target", "value": "prod"})
    );
    assert_eq!(card["actions"][0]["type"], "Action.Submit");
    assert_eq!(card["actions"][0]["title"], "Approve");
    assert_eq!(
        card["actions"][0]["data"],
        json!({"action_id": "approve", "approval_digest": "dg1", "decision": "granted"})
    );
    assert_eq!(card["actions"][1]["data"]["decision"], "denied");
    // The numbered fallback is answerable.
    let choice = r.hub.take_option(CONV, 2).unwrap();
    assert_eq!(choice.action_id, "deny");
}

#[test]
fn only_a_refused_post_is_safe_to_retry() {
    let r = rig(4000);
    for status in [408, 425, 429] {
        r.fake.fail_next(status, Some(7));
        let p = msg(&status.to_string(), "x");
        let e = err_of(r.handler.outbound(p.clone()));
        assert_eq!(e.code, code::RETRYABLE);
        assert!(e.is_nothing_sent());
        assert_eq!(e.data.unwrap()["retry_after_ms"], 7000);
        r.handler.outbound(p).unwrap();
    }
    for status in [500, 502, 503, 504] {
        r.fake.fail_next(status, Some(7));
        let p = msg(&status.to_string(), "x");
        let e = err_of(r.handler.outbound(p.clone()));
        assert_eq!(e.code, code::UNCONFIRMED);
        assert!(!e.is_nothing_sent());
        assert_eq!(e.data.unwrap()["http_status"], status);
        assert_eq!(err_of(r.handler.outbound(p)).code, code::UNCONFIRMED);
    }
    r.fake.fail_next(400, None);
    assert_eq!(
        err_of(r.handler.outbound(msg("c", "x"))).code,
        code::TERMINAL
    );
    r.fake.fail_next(403, None);
    assert_eq!(
        err_of(r.handler.outbound(msg("d", "x"))).code,
        code::TERMINAL
    );
}

/// Teams still has nothing after the second refusal. A card it may have taken stays in doubt,
/// whatever a later try is told.
#[test]
fn a_second_refusal_says_what_is_known_of_the_first() {
    let r = rig(4000);
    for _ in 0..2 {
        r.fake.fail_next(429, None);
        let e = err_of(r.handler.outbound(msg("twice", "x")));
        assert!(e.is_nothing_sent(), "{e}");
    }
    r.handler.outbound(msg("twice", "x")).unwrap();
    let mut card = msg("card", "x");
    card.composed_ui = Some(ComposedUi {
        title: "Run the deploy?".into(),
        body: "Production".into(),
        facts: vec![],
        actions: vec![],
    });
    for status in [503, 429] {
        r.fake.fail_next(status, None);
        let e = err_of(r.handler.outbound(card.clone()));
        assert_eq!(e.code, code::RETRYABLE);
        assert!(!e.is_nothing_sent(), "{status}: it may be there");
    }
    r.handler.outbound(card).unwrap();
}

/// The words or a picture on its own may be there from an earlier try, so a pause that meets the
/// rest can't say that nothing was sent.
#[test]
fn a_pause_after_part_of_it_arrived_never_says_nothing_was_sent() {
    for (words, first) in [("Here you go", 200), ("", 503)] {
        let r = rig(4000);
        let dir = tempfile::tempdir().unwrap();
        let mut p = msg("k", words);
        p.attachments = vec![staged(dir.path(), "one.png", "image/png", &png(3, 2))];
        r.fake.fail_next(first, None);
        if first == 200 {
            r.fake.fail_next(429, None);
        }
        let e = err_of(r.handler.outbound(p.clone()));
        assert!(!e.is_nothing_sent(), "{e}");
        r.handler.pause(true);
        let e = err_of(r.handler.outbound(p));
        assert!(e.is_paused() && !e.is_nothing_sent(), "{e}");
    }
}

#[test]
fn unreachable_connector_is_retryable() {
    let r = rig(4000);
    r.hub.remember(
        "19:gone",
        ConversationRef {
            service_url: "http://127.0.0.1:1".into(),
            bot: Account::default(),
            user: Account::default(),
        },
    );
    let mut p = msg("k", "x");
    p.conversation_id = "19:gone".into();
    let e = err_of(r.handler.outbound(p));
    assert_eq!(e.code, code::RETRYABLE);
    assert!(e.is_nothing_sent(), "nobody answered the connection");
}

#[test]
fn replayed_idempotency_key_returns_the_same_receipt_without_resending() {
    let r = rig(4000);
    let first = r.handler.outbound(msg("same", "hello")).unwrap();
    let again = r.handler.outbound(msg("same", "hello")).unwrap();
    assert_eq!(first, again);
    assert_eq!(r.fake.posts().len(), 1);
}

#[test]
fn retry_after_partial_delivery_sends_only_the_missing_chunks() {
    let r = rig(100);
    let text = (0..60)
        .map(|i| format!("w{i:02}"))
        .collect::<Vec<_>>()
        .join(" ");
    r.fake.fail_next(200, None);
    r.fake.fail_next(429, None);
    let e = err_of(r.handler.outbound(msg("multi", &text)));
    assert_eq!(e.code, code::RETRYABLE);
    assert!(!e.is_nothing_sent(), "they have the first part");
    // Refused for good instead, it must not read as if nothing was sent.
    r.fake.fail_next(403, None);
    let e = err_of(r.handler.outbound(msg("multi", &text)));
    assert_eq!(e.code, code::TERMINAL);
    assert_eq!(e.data.unwrap()["may_have_arrived"], true);
    let receipt = r.handler.outbound(msg("multi", &text)).unwrap();
    assert_eq!(receipt.external_message_id, "m1");
    assert_eq!(receipt.other_message_ids[0], "m2");
    let ok: Vec<String> = r
        .fake
        .posts()
        .iter()
        .map(|p| p.body["text"].as_str().unwrap().to_string())
        .collect();
    // Posts: chunk 1 ok, chunk 2 failed, then chunk 2.. again; chunk 1 is never repeated.
    assert_eq!(
        ok[0],
        ok.iter().find(|t| t.starts_with("w00")).unwrap().clone()
    );
    assert_eq!(ok.iter().filter(|t| t.starts_with("w00")).count(), 1);
    assert_eq!(ok[1], ok[2]);
}

#[test]
fn unknown_conversation_empty_text_and_pause_are_refused_clearly() {
    let r = rig(4000);
    let mut p = msg("k", "x");
    p.conversation_id = "19:never-seen".into();
    let refused = |p, code| {
        let e = err_of(r.handler.outbound(p));
        assert_eq!(e.code, code);
        assert!(e.is_nothing_sent(), "{e}");
    };
    refused(p, code::TERMINAL);
    refused(msg("e", "  "), code::TERMINAL);
    r.handler.pause(true);
    refused(msg("p", "x"), code::RETRYABLE);
    r.handler.pause(false);
    assert!(r.handler.outbound(msg("p", "x")).is_ok());
}

#[test]
fn outbound_attachments_are_noted_not_silently_dropped() {
    let r = rig(4000);
    let mut p = msg("k", "here you go");
    p.attachments = vec![
        attachment(
            "attachment:x:1",
            Some("Q3 `report`\nfinal.pdf"),
            "application/pdf",
            12_390,
        ),
        attachment("attachment:x:2", None, "image/png", 512),
    ];
    let err = err_of(r.handler.outbound(p));
    assert_eq!(err.data, Some(json!({"partial": true})));
    let text = r.fake.posts()[0].body["text"].as_str().unwrap().to_string();
    assert_eq!(
        text,
        "here you go\n\n(2 attachments not delivered)\n- `Q3 report final.pdf` (application/pdf, 12.1 KB)\n- `attachment 2` \
         (image/png, 512 B)"
    );
    assert_eq!(
        err.message,
        "The text arrived. `Q3 report final.pdf` didn't arrive: its file isn't here. \
         `attachment 2` didn't arrive: its file isn't here. Don't send again what arrived."
    );
    let noted = r.events("attachments_not_delivered");
    assert_eq!(noted.len(), 1);
    assert_eq!(noted[0].level, Level::Warn);
    assert_eq!(noted[0].attrs["count"], 2);
}

#[test]
fn attachment_note_stands_alone_counts_the_overflow_and_trims_long_labels() {
    let r = rig(4000);
    let mut p = msg("k", "  ");
    p.attachments = (0..12)
        .map(|i| attachment(&format!("attachment:x:{i}"), None, "", 5 * 1024 * 1024))
        .collect();
    p.attachments[0].name = Some("n".repeat(200));
    let err = err_of(r.handler.outbound(p));
    assert_eq!(err.data, Some(json!({"partial": true})));
    let text = r.fake.posts()[0].body["text"].as_str().unwrap().to_string();
    assert!(
        text.starts_with("(12 attachments not delivered)"),
        "the note stands alone: {text}"
    );
    assert!(text.contains(&format!("- `{}\u{2026}` (", "n".repeat(79))));
    assert!(text.contains("- `attachment 2` (unknown type, 5.0 MB)"));
    assert!(text.contains("- `attachment 10` ("));
    assert!(!text.contains("attachment 11"));
    assert!(text.ends_with("- and 2 more"));

    let mut one = msg("k2", "see attached");
    one.attachments = vec![attachment(
        "attachment:y:1",
        Some("a.txt"),
        "text/plain",
        3 << 30,
    )];
    err_of(r.handler.outbound(one));
    let text = r.fake.posts()[1].body["text"].as_str().unwrap().to_string();
    assert!(text.contains("(1 attachment not delivered)"), "{text}");
    assert!(text.ends_with("- `a.txt` (text/plain, 3.0 GB)"), "{text}");
}

#[test]
fn stream_attachments_are_listed_under_the_final_text() {
    let r = rig(4000);
    r.feed(OutboundKind::StreamStart, "sa-0", "s-att", "Partial");
    let mut fin = params(
        OutboundKind::StreamFinal,
        "sa-f",
        Some("s-att"),
        "Partial answer",
    );
    fin.attachments = vec![attachment(
        "attachment:s:1",
        Some("one.png"),
        "image/png",
        10,
    )];
    r.handler.outbound(fin).unwrap();
    let text = &r.chat()[0].0;
    assert!(
        text.starts_with("Partial answer\n\n(1 attachment not delivered)"),
        "{text}"
    );
    assert!(text.contains("- `one.png` (image/png, 10 B)"), "{text}");
    assert_eq!(r.events("attachments_not_delivered").len(), 1);
}

/// A `w` by `h` PNG that any reader opens, uncompressed.
fn png(w: u32, h: u32) -> Vec<u8> {
    let mut rows = Vec::new();
    for y in 0..h {
        rows.push(0);
        rows.extend((0..w * 3).map(|x| (x ^ y) as u8));
    }
    let mut zlib = vec![0x78, 1];
    let mut chunks = rows.chunks(65_535).peekable();
    while let Some(c) = chunks.next() {
        let len = c.len() as u16;
        zlib.push(u8::from(chunks.peek().is_none()));
        zlib.extend(len.to_le_bytes());
        zlib.extend((!len).to_le_bytes());
        zlib.extend(c);
    }
    let (a, b) = rows.iter().fold((1u32, 0u32), |(a, b), &x| {
        let a = (a + u32::from(x)) % 65_521;
        (a, (b + a) % 65_521)
    });
    zlib.extend((b << 16 | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let head = [&w.to_be_bytes()[..], &h.to_be_bytes(), &[8, 2, 0, 0, 0]].concat();
    for (kind, data) in [(b"IHDR", head), (b"IDAT", zlib), (b"IEND", vec![])] {
        let body = [&kind[..], &data].concat();
        let crc = body.iter().fold(!0u32, |crc, &x| {
            (0..8).fold(crc ^ u32::from(x), |c, _| {
                c >> 1 ^ (0xedb8_8320 & (c & 1).wrapping_neg())
            })
        });
        out.extend((data.len() as u32).to_be_bytes());
        out.extend(body);
        out.extend((!crc).to_be_bytes());
    }
    out
}

/// A staged file, as the host hands one over.
fn staged(dir: &std::path::Path, name: &str, mime: &str, bytes: &[u8]) -> AttachmentRef {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    AttachmentRef {
        path: Some(path.to_string_lossy().into_owned()),
        ..attachment(name, Some(name), mime, bytes.len() as u64)
    }
}

/// The picture a post carries: its type, its name and its bytes.
fn shown(body: &serde_json::Value) -> (String, String, Vec<u8>) {
    use base64::Engine as _;
    let a = &body["attachments"][0];
    let mime = a["contentType"].as_str().unwrap().to_string();
    let url = a["contentUrl"].as_str().unwrap();
    let data = url.strip_prefix(&format!("data:{mime};base64,")).unwrap();
    let bytes = base64::engine::general_purpose::STANDARD.decode(data);
    (mime, a["name"].as_str().unwrap().into(), bytes.unwrap())
}

#[test]
fn pictures_arrive_inside_their_own_messages_under_the_words() {
    let r = rig(4000);
    let dir = tempfile::tempdir().unwrap();
    let small = png(3, 2);
    let mut p = msg("k", "The plan so far:");
    p.attachments = vec![
        staged(dir.path(), "one.png", "image/png", &small),
        staged(dir.path(), "two.png", "image/png", &small),
    ];
    let receipt = r.handler.outbound(p.clone()).unwrap();
    assert_eq!(receipt.external_message_id, "m1");
    assert_eq!(receipt.other_message_ids, ["m2", "m3"]);
    let posts = r.fake.posts();
    assert_eq!(posts.len(), 3);
    assert_eq!(posts[0].body["text"], "The plan so far:");
    assert!(posts[0].body.get("attachments").is_none());
    for (post, name) in posts[1..].iter().zip(["one.png", "two.png"]) {
        assert_eq!(post.body["text"], "");
        assert_eq!(post.body["attachments"].as_array().unwrap().len(), 1);
        assert_eq!(
            shown(&post.body),
            ("image/png".into(), name.into(), small.clone())
        );
    }
    // The same send again posts nothing more and says the same.
    let again = r.handler.outbound(p).unwrap();
    assert_eq!(again.external_message_id, "m1");
    assert_eq!(again.other_message_ids, ["m2", "m3"]);
    assert_eq!(r.fake.posts().len(), 3);

    let mut alone = msg("alone", " ");
    alone.attachments = vec![staged(dir.path(), "one.png", "image/png", &small)];
    r.handler.outbound(alone).unwrap();
    let posts = r.fake.posts();
    assert_eq!(posts.len(), 4, "a picture needs no words");
    assert_eq!(shown(&posts[3].body).1, "one.png");
    assert!(r.events("attachments_not_delivered").is_empty());
}

#[test]
fn a_picture_too_big_for_teams_is_made_to_fit() {
    if !cfg!(target_os = "macos") && std::process::Command::new("ffmpeg").output().is_err() {
        return;
    }
    let r = rig(4000);
    let dir = tempfile::tempdir().unwrap();
    let mut p = msg("k", "");
    p.attachments = vec![staged(dir.path(), "wide.png", "image/png", &png(2048, 512))];
    r.handler.outbound(p).unwrap();
    let (mime, name, bytes) = shown(&r.fake.posts()[0].body);
    assert!(bytes.len() <= 1024 * 1024);
    assert_eq!((mime.as_str(), name.as_str()), ("image/png", "wide.png"));
    assert_eq!(bytes[16..24], [0, 0, 4, 0, 0, 0, 1, 0], "1024 by 256");
}

/// #5503: the words arrive whatever becomes of the files, and the agent hears which didn't.
#[test]
fn a_refused_file_takes_no_words_with_it() {
    let r = rig(4000);
    let dir = tempfile::tempdir().unwrap();
    let mut p = msg("k", "Here you go");
    p.attachments = vec![
        staged(dir.path(), "notes.pdf", "application/pdf", b"%PDF-1.7"),
        staged(dir.path(), "one.png", "image/png", &png(3, 2)),
        staged(dir.path(), "two.png", "image/png", &png(2, 3)),
    ];
    r.fake.fail_next_after(1, 413);
    let err = err_of(r.handler.outbound(p.clone()));
    assert_eq!(
        err.message,
        "The text arrived. `notes.pdf` didn't arrive: Teams takes only pictures from an agent. \
         `one.png` didn't arrive: connector answered HTTP 413. `two.png` arrived. Don't send \
         again what arrived."
    );
    assert_eq!(err.data, Some(json!({"partial": true})));
    let chat = r.fake.chat();
    assert!(
        chat[0]
            .text
            .starts_with("Here you go\n\n(1 attachment not delivered)")
    );
    assert_eq!(
        chat.len(),
        2,
        "the words and the picture after the refused one"
    );
    // Asked again, it says the same and posts nothing.
    let posts = r.fake.posts().len();
    assert_eq!(err_of(r.handler.outbound(p)).message, err.message);
    assert_eq!(r.fake.posts().len(), posts);

    // A refusal is still told once a later picture, held up at first, has gone.
    let mut p = msg("k2", "");
    p.attachments = vec![
        staged(dir.path(), "one.png", "image/png", &png(3, 2)),
        staged(dir.path(), "two.png", "image/png", &png(2, 3)),
        staged(dir.path(), "three.png", "image/png", &png(2, 3)),
    ];
    r.fake.fail_next(413, None);
    r.fake.fail_next(429, None);
    let held = err_of(r.handler.outbound(p.clone()));
    assert_eq!(held.code, code::RETRYABLE);
    assert_eq!(
        held.message,
        "`one.png` didn't arrive: connector answered HTTP 413. `two.png` didn't get an answer: \
         connector answered HTTP 429. `three.png` wasn't tried. Don't send again what arrived."
    );
    // What went is counted by file, so one that can only be read later isn't sent in its place.
    let before = r.fake.posts().len();
    let then = err_of(r.handler.outbound(p));
    assert!(
        then.message.starts_with("`one.png` didn't arrive: "),
        "{then:?}"
    );
    assert_eq!(r.fake.posts().len(), before + 2);
}

#[test]
fn a_picture_whose_answer_is_lost_is_not_posted_twice() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = msg("k", "Here you go");
    p.attachments = vec![staged(dir.path(), "one.png", "image/png", &png(3, 2))];
    let mut r = Restarting::new();
    r.dies_at(2);
    let first = r.rig.handler.outbound(p.clone()).unwrap_err();
    assert_eq!(first.code, code::UNCONFIRMED);
    assert!(
        first
            .message
            .starts_with("The text arrived. `one.png` didn't get an answer: "),
        "{first:?}"
    );
    r.restart_from("then.json");
    assert_eq!(r.send(&p).unwrap_err().code, code::UNCONFIRMED);
    assert_eq!(r.rig.fake.posts().len(), 2);

    // One Teams was too busy for goes out on the next try, without the words again.
    let mut r = Restarting::new();
    r.rig.fake.fail_next_after(1, 429);
    assert_eq!(r.send(&p).unwrap_err().code, code::RETRYABLE);
    r.restart_from("live.json");
    assert_eq!(r.send(&p).unwrap(), "m1");
    assert_eq!(r.rig.fake.chat().len(), 2);
}

/// The wire shape of Teams' own streaming: the first piece opens it, each later one holds the
/// whole text so far at most once a second, and a message under the same stream ends it.
#[test]
fn a_reply_streams_the_way_teams_does_and_no_message_is_edited() {
    let r = rig(4000);
    r.hub.heard(CONV, "asked-1");
    let sid = "s1";
    r.feed(OutboundKind::StreamStart, "s1-0", sid, "Hel");
    r.feed(OutboundKind::StreamUpdate, "s1-1", sid, "Hello wor");
    r.feed(OutboundKind::StreamUpdate, "s1-2", sid, "Hello world");
    let t = now_ms();
    r.handler.tick(t);
    assert_eq!(r.chat(), [("Hel".into(), true)], "a second hasn't passed");
    r.handler.tick(t + 1_000);
    assert_eq!(r.chat(), [("Hello world".into(), true)]);
    r.handler.tick(t + 3_000);
    assert_eq!(r.fake.posts().len(), 2, "nothing new to show");
    let fin = r
        .handler
        .outbound(params(
            OutboundKind::StreamFinal,
            "s1-9",
            Some(sid),
            "Hello world!",
        ))
        .unwrap();
    assert_eq!(fin.external_message_id, "m1");
    assert_eq!(r.chat(), [("Hello world!".into(), false)]);

    let posts = r.fake.posts();
    assert_eq!(posts.len(), 3);
    for post in &posts {
        assert_eq!(
            (post.method.as_str(), post.path.as_str()),
            ("POST", CONV_PATH)
        );
        // Named so Teams draws it the new way; the plain address keeps it out of a thread.
        assert_eq!(post.body["replyToId"], "asked-1");
    }
    let info = |i: usize| {
        (
            posts[i].body["type"].clone(),
            posts[i].body["entities"][0].clone(),
        )
    };
    let piece =
        |n: u64| json!({"type": "streaminfo", "streamType": "streaming", "streamSequence": n});
    assert_eq!(info(0), (json!("typing"), piece(1)));
    let mut second = piece(2);
    second["streamId"] = json!("m1");
    assert_eq!(info(1), (json!("typing"), second));
    assert_eq!(
        info(2),
        (
            json!("message"),
            json!({"type": "streaminfo", "streamType": "final", "streamId": "m1"})
        )
    );
}

/// Whatever a message is made of, each piece goes on from the last, so Teams takes them all and
/// nobody sees words change.
#[test]
fn text_already_on_screen_never_changes_while_the_rest_is_written() {
    let text = "# Plan for today\n\nTwo things 👍🏽 first\n**Bold start** and *more*\n\
        2024 was fine\n1. one\n2. two\n\n| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n\n\
        ```rs\n# not a heading\nlet x = 1;\n```\n> quoted\n> more\n- item 🙂\n- last [link](https://example.test/a)";
    let r = rig_with(OutboundConfig {
        stream_every_ms: 0,
        ..OutboundConfig::default()
    });
    let mut so_far = String::new();
    for (i, c) in text.chars().enumerate() {
        so_far.push(c);
        r.feed(OutboundKind::StreamUpdate, &format!("c{i}"), "s", &so_far);
        r.handler.tick(now_ms());
    }
    r.feed(OutboundKind::StreamFinal, "end", "s", text);
    assert!(r.events("stream_piece_failed").is_empty());
    assert_eq!(r.puts(), 0);
    assert_eq!(
        r.chat(),
        [(
            sense_teams::chunk_teams_markdown(text, 4000, 24_000).remove(0),
            false
        )]
    );
}

#[test]
fn a_channel_reply_streams_in_its_thread() {
    let r = rig(4000);
    for (kind, key, text) in [
        (OutboundKind::StreamStart, "t0", "On"),
        (OutboundKind::StreamFinal, "t1", "On it"),
    ] {
        let mut p = params(kind, key, Some("s"), text);
        p.thread_id = Some("root-7".into());
        r.handler.outbound(p).unwrap();
    }
    let posts = r.fake.posts();
    assert_eq!(posts[0].path, format!("{CONV_PATH}/root-7"));
    assert_eq!(posts[1].path, CONV_PATH, "the stream id places the rest");
    assert!(posts.iter().all(|p| p.body["replyToId"] == "root-7"));
}

/// An organization can switch streaming off, and only some chats take it.
#[test]
fn a_reply_teams_will_not_stream_arrives_once_and_whole() {
    let r = rig(4000);
    r.fake.fail_next(403, None);
    r.feed(OutboundKind::StreamStart, "n0", "s", "The first words");
    r.feed(
        OutboundKind::StreamUpdate,
        "n1",
        "s",
        "The first words and more",
    );
    r.handler.tick(now_ms() + 5_000);
    assert_eq!(r.fake.posts().len(), 1, "refused once, not asked again");
    assert_eq!(r.events("stream_piece_failed")[0].attrs["http_status"], 403);
    r.feed(
        OutboundKind::StreamFinal,
        "n2",
        "s",
        "The first words and the rest.",
    );
    assert_eq!(r.chat(), [("The first words and the rest.".into(), false)]);
    assert_eq!(r.puts(), 0);
}

/// Teams ends a stream after ten minutes, and can refuse one piece of it at any time.
#[test]
fn a_stream_teams_cuts_off_is_finished_in_the_same_message() {
    // Whether a piece is refused, whether the close is, and the edits it then takes.
    for (piece, close, edits) in [(true, false, 0), (true, true, 1), (false, true, 1)] {
        let r = rig(4000);
        r.feed(OutboundKind::StreamStart, "c0", "s", "Half of");
        r.feed(OutboundKind::StreamUpdate, "c1", "s", "Half of the ans");
        for _ in 0..usize::from(piece) + usize::from(close) {
            r.fake.fail_next_with_body(
                403,
                None,
                r#"{"error":{"message":"Content stream finished due to exceeded streaming time."}}"#,
            );
        }
        if piece {
            r.handler.tick(now_ms() + 2_000);
        }
        let fin = params(
            OutboundKind::StreamFinal,
            "c2",
            Some("s"),
            "Half of the answer.",
        );
        assert_eq!(r.handler.outbound(fin).unwrap().external_message_id, "m1");
        assert_eq!(r.chat(), [("Half of the answer.".into(), false)]);
        assert_eq!(r.puts(), edits);
    }
}

#[test]
fn a_final_that_does_not_go_on_from_the_stream_still_ends_it_whole() {
    let r = rig(4000);
    r.feed(OutboundKind::StreamStart, "d0", "s", "One thing");
    r.feed(OutboundKind::StreamFinal, "d1", "s", "Another thing");
    assert_eq!(r.chat(), [("Another thing".into(), false)]);
}

#[test]
fn stream_final_failure_is_retryable_and_a_retry_lands() {
    let r = rig(4000);
    r.feed(OutboundKind::StreamStart, "s2-0", "s2", "Hi");
    r.fake.fail_next(502, None);
    let fin = params(OutboundKind::StreamFinal, "s2-f", Some("s2"), "Hi there");
    let err = err_of(r.handler.outbound(fin.clone()));
    assert_eq!(err.code, code::RETRYABLE);
    assert_eq!(r.events("stream_flush_failed")[0].attrs["http_status"], 502);
    // The host has it now: neither upkeep nor a shutdown may finish it as well.
    r.handler.tick(now_ms() + 60_000);
    r.handler.flush_all();
    assert_eq!(r.fake.posts().len(), 2);
    r.handler.outbound(fin).unwrap();
    assert_eq!(r.chat(), [("Hi there".into(), false)]);
}

#[test]
fn a_stream_the_host_stops_feeding_is_closed_whole_and_a_late_final_goes_in_it() {
    let r = rig(4000);
    r.feed(OutboundKind::StreamStart, "s3-0", "s3", "Start");
    r.feed(
        OutboundKind::StreamUpdate,
        "s3-1",
        "s3",
        "Start of an answer",
    );
    let t = now_ms() + 60_000;
    // Tried again until it lands, but no faster than Teams takes it.
    r.fake.fail_next(429, Some(5));
    r.handler.tick(t);
    r.handler.tick(t + 1_000);
    assert_eq!(r.fake.posts().len(), 2);
    r.handler.tick(t + 5_000);
    assert_eq!(r.chat(), [("Start of an answer".into(), false)]);
    r.handler.tick(t + 10_000);
    let same = params(
        OutboundKind::StreamFinal,
        "s3-f",
        Some("s3"),
        "Start of an answer",
    );
    r.handler.outbound(same).unwrap();
    assert_eq!(r.fake.posts().len(), 3, "it already says so");
}

#[test]
fn a_stream_closed_early_takes_the_rest_of_its_answer() {
    let r = rig(4000);
    r.feed(OutboundKind::StreamStart, "e0", "s", "Start");
    r.handler.tick(now_ms() + 20_000);
    r.feed(OutboundKind::StreamFinal, "e1", "s", "Start and end");
    assert_eq!(r.chat(), [("Start and end".into(), false)]);
}

#[test]
fn old_streams_are_forgotten_after_ten_minutes() {
    let r = rig(4000);
    r.feed(
        OutboundKind::StreamStart,
        "o0",
        "s-old",
        "Start of an answer",
    );
    let t = now_ms() + 60_000;
    r.handler.tick(t);
    r.handler.tick(t + 600_001);
    // A very late final is posted as a fresh message.
    r.feed(
        OutboundKind::StreamFinal,
        "o1",
        "s-old",
        "Start of an answer",
    );
    assert_eq!(r.chat().len(), 2);
}

#[test]
fn shutdown_closes_open_streams() {
    let r = rig(4000);
    r.feed(OutboundKind::StreamStart, "s4-0", "s4", "Half");
    r.feed(
        OutboundKind::StreamUpdate,
        "s4-1",
        "s4",
        "Half a thought, finished",
    );
    r.handler.shutdown("test");
    assert_eq!(r.chat(), [("Half a thought, finished".into(), false)]);
}

#[test]
fn a_reply_past_teams_size_limit_ends_its_stream_and_goes_on_below() {
    let r = rig_with(OutboundConfig {
        max_bytes: 100,
        ..OutboundConfig::default()
    });
    let long = (0..60)
        .map(|i| format!("w{i:02}"))
        .collect::<Vec<_>>()
        .join(" ");
    r.feed(OutboundKind::StreamStart, "s5-0", "s5", "w00 w01");
    // The second part fails once; the retry repeats nothing.
    let fin = params(OutboundKind::StreamFinal, "s5-f", Some("s5"), &long);
    r.fake.fail_next_after(1, 429);
    err_of(r.handler.outbound(fin.clone()));
    assert_eq!(r.handler.outbound(fin).unwrap().external_message_id, "m1");
    let chat = r.chat();
    assert!(chat.len() >= 3 && chat.iter().all(|(_, open)| !open));
    let texts: Vec<_> = chat.into_iter().map(|(text, _)| text).collect();
    assert_eq!(texts.join(" "), long);
}

#[test]
fn final_without_a_known_stream_still_delivers() {
    let r = rig(4000);
    r.feed(OutboundKind::StreamFinal, "orphan", "gone", "the answer");
    assert_eq!(r.chat(), [("the answer".into(), false)]);
}

#[test]
fn a_stream_needs_its_id_and_waits_while_paused() {
    let r = rig(4000);
    let nameless = params(OutboundKind::StreamStart, "x0", None, "hi");
    assert_eq!(err_of(r.handler.outbound(nameless)).code, code::TERMINAL);
    r.handler.pause(true);
    let paused = params(OutboundKind::StreamStart, "x1", Some("s"), "hi");
    assert_eq!(err_of(r.handler.outbound(paused)).code, code::RETRYABLE);
    assert!(r.chat().is_empty());
}

#[test]
fn typing_sends_keepalives_until_stopped_even_while_paused() {
    let r = rig(4000);
    let typing = |state| TypingParams {
        meta: HostMeta {
            nonce: "n".into(),
            seq: 1,
        },
        transport: "teams".into(),
        conversation_id: CONV.into(),
        thread_id: None,
        state,
    };
    r.handler.typing(typing(TypingState::Start));
    assert_eq!(r.fake.posts().len(), 1);
    assert_eq!(r.fake.posts()[0].body["type"], "typing");
    let now = ouro_sense_sdk::now_ms();
    r.handler.tick(now + 1_000);
    assert_eq!(r.fake.posts().len(), 1, "not due yet");
    r.handler.tick(now + 4_000);
    assert_eq!(r.fake.posts().len(), 2, "keepalive");
    r.handler.typing(typing(TypingState::Stop));
    r.handler.tick(now + 8_000);
    assert_eq!(r.fake.posts().len(), 2);
    r.handler.pause(true);
    r.handler.typing(typing(TypingState::Start));
    assert_eq!(r.fake.posts().len(), 3);
}

#[test]
fn typing_keepalive_stops_on_outbound_send_and_max_duration() {
    let r = rig(4000);
    let typing = |state| TypingParams {
        meta: HostMeta {
            nonce: "n".into(),
            seq: 1,
        },
        transport: "teams".into(),
        conversation_id: CONV.into(),
        thread_id: None,
        state,
    };

    // 1. Outbound message immediately stops active typing keepalives.
    r.handler.typing(typing(TypingState::Start));
    let now = ouro_sense_sdk::now_ms();
    r.handler.tick(now + 3_600);
    assert_eq!(r.fake.posts().len(), 2, "initial + 1 keepalive at ~3.5s");
    r.handler
        .outbound(msg("reply-stops-typing", "done"))
        .unwrap();
    let count_after_send = r.fake.posts().len();
    r.handler.tick(now + 10_000);
    assert_eq!(
        r.fake.posts().len(),
        count_after_send,
        "outbound reply must stop typing keepalives"
    );

    // 2. StreamStart also stops typing keepalives.
    r.handler.typing(typing(TypingState::Start));
    let before_stream = r.fake.posts().len();
    r.handler
        .outbound(params(
            OutboundKind::StreamStart,
            "ss-1",
            Some("st-t"),
            "Starting",
        ))
        .unwrap();
    let after_stream = r.fake.posts().len();
    assert_eq!(after_stream, before_stream + 1);
    r.handler.tick(now + 8_000);
    assert_eq!(
        r.fake.posts().len(),
        after_stream,
        "stream start must stop typing keepalives"
    );

    r.handler
        .outbound(params(
            OutboundKind::StreamFinal,
            "ss-2",
            Some("st-t"),
            "Starting",
        ))
        .unwrap();

    // 3. Max duration (~120s) bounds keepalive even without TypingState::Stop.
    r.handler.typing(typing(TypingState::Start));
    let start_ts = ouro_sense_sdk::now_ms();
    let before_max = r.fake.posts().len();
    r.handler.tick(start_ts + 3_600);
    assert_eq!(r.fake.posts().len(), before_max + 1);
    r.handler.tick(start_ts + 125_000);
    assert_eq!(
        r.fake.posts().len(),
        before_max + 1,
        "typing expires cleanly past typing_max_ms"
    );
}

#[test]
fn bot_api_refreshes_oauth_token_once_on_401_and_tracks_health() {
    use sense_teams::{ClientCredentials, SendHealth, TokenProvider};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RotatingToken {
        generation: AtomicUsize,
        invalidations: AtomicUsize,
    }

    impl TokenProvider for RotatingToken {
        fn token(&self) -> Result<String, String> {
            let n = self.generation.load(Ordering::SeqCst);
            Ok(format!("tok-v{n}"))
        }

        fn invalidate(&self) {
            self.invalidations.fetch_add(1, Ordering::SeqCst);
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
    }

    let fake = Fake::start();
    let health = Arc::new(SendHealth::new());
    let tokens = Arc::new(RotatingToken {
        generation: AtomicUsize::new(1),
        invalidations: AtomicUsize::new(0),
    });
    let api = BotApi::with_send_health(tokens.clone(), true, Arc::clone(&health));
    let conv = ConversationRef {
        service_url: fake.url.clone(),
        bot: Account {
            id: "28:bot-1".into(),
            name: None,
            aad_object_id: None,
        },
        user: Account::default(),
    };

    // First attempt gets 401 -> token invalidated & refreshed -> second attempt succeeds.
    fake.fail_next(401, None);
    let act = BotApi::message_activity(CONV, &conv, "hello", None, vec![]);
    let id = api.send(CONV, &conv, None, &act).unwrap();
    assert_eq!(id, "m1");
    assert_eq!(tokens.invalidations.load(Ordering::SeqCst), 1);
    let posts = fake.posts();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0].auth.as_deref(), Some("Bearer tok-v1"));
    assert_eq!(posts[1].auth.as_deref(), Some("Bearer tok-v2"));
    assert_eq!(health.snapshot().consecutive_send_failures, 0);
    assert!(health.snapshot().last_success_ms.is_some());

    // Two consecutive 401s fail cleanly after exactly one refresh retry and record health failure.
    fake.fail_next(401, None);
    fake.fail_next(401, None);
    let err = api.send(CONV, &conv, None, &act).unwrap_err();
    assert_eq!(err.code, code::TERMINAL);
    assert_eq!(tokens.invalidations.load(Ordering::SeqCst), 2);
    assert_eq!(fake.posts().len(), 4);
    assert_eq!(health.snapshot().consecutive_send_failures, 1);

    // Also verify ClientCredentials fetches, caches, refreshes on invalidate, and scrubs secrets.
    let oauth_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let oauth_url = format!(
        "http://{}/token",
        oauth_server.server_addr().to_ip().unwrap()
    );
    let secret = "super-secret-oauth-client-secret";
    let secret_copy = secret.to_string();
    std::thread::spawn(move || {
        for (idx, mut req) in oauth_server.incoming_requests().take(3).enumerate() {
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            let resp = match idx {
                0 => tiny_http::Response::from_string(
                    json!({"access_token": "oauth-1", "expires_in": "3600"}).to_string(),
                ),
                1 => tiny_http::Response::from_string(
                    json!({"access_token": "oauth-2", "expires_in": 3600}).to_string(),
                ),
                _ => tiny_http::Response::from_string(
                    json!({"error_description": format!("bad client_secret={secret_copy}")})
                        .to_string(),
                )
                .with_status_code(401),
            };
            let _ = req.respond(resp);
        }
    });

    let creds = ClientCredentials::with_endpoint(APP_ID, secret, &oauth_url, "scope");
    assert_eq!(creds.token().unwrap(), "oauth-1");
    assert_eq!(creds.token().unwrap(), "oauth-1", "cached");
    creds.invalidate();
    assert_eq!(creds.token().unwrap(), "oauth-2", "refreshed");
    creds.invalidate();
    let token_err = creds.token().unwrap_err();
    assert!(!token_err.contains(secret), "leaked secret: {token_err}");
    assert!(token_err.contains("[REDACTED]"));
}

/// Teams joins the two sides of a lone newline inside a paragraph with nothing between them.
#[test]
fn a_line_break_inside_a_paragraph_reaches_teams_as_a_paragraph_break() {
    use sense_teams::chunk_teams_markdown;
    let render = |text: &str| chunk_teams_markdown(text, 4000, 24_000).concat();

    // A line right after a list, which Teams showed as "basilThe".
    let sent = "Here is what the garden needs this week:\n- water for the tomatoes\n- a stake for the beans\n- a trim for the basil\nThe rest can wait.\n\nI'll check again on Friday.";
    assert_eq!(render(sent), sent.replace("basil\nThe", "basil\n\nThe"));

    for (text, shown) in [
        ("one\ntwo", "one\n\ntwo"),
        ("one\n    two", "one\n\ntwo"),
        ("# Title\nbody", "**Title**\n\nbody"),
        (
            "| a | b |\n|---|---|\n| 1 | 2 |\nafter",
            "- a: 1, b: 2\n\nafter",
        ),
        ("- a\n  more\n- b", "- a\n\n  more\n- b"),
        ("in\n2026. That year", "in\n\n2026. That year"),
        ("**bold**\n-5 degrees", "**bold**\n\n-5 degrees"),
        ("> one\n> two", "> one\n>\n> two"),
        ("> one\ntwo", "> one\n\ntwo"),
    ] {
        assert_eq!(render(text), shown);
    }
    for unchanged in [
        "one\n\ntwo",
        "1. a\n2. b\n   - c",
        "> - a\n> - b",
        "text\n> quote",
        "```\na\nb\n```\nafter",
        "> ```\n> a\n> b\n> ```",
        "code:\n\n    a\n    b",
    ] {
        assert_eq!(render(unchanged), unchanged);
    }
}

#[test]
fn markdown_chunking_preserves_code_fences_links_and_byte_budget() {
    use sense_teams::chunk_teams_markdown;

    // 1. Code fence splitting closes and reopens with the exact language info string.
    let code = format!(
        "Intro line\n```rust\n{}\n```",
        (0..20)
            .map(|i| format!("let value_{i:02} = compute_something({i});"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let chunks = chunk_teams_markdown(&code, 120, 24_000);
    assert!(chunks.len() >= 3);
    for (idx, chunk) in chunks.iter().enumerate() {
        assert!(
            chunk.chars().count() <= 120,
            "chunk {idx} exceeded max_chars"
        );
        let fence_lines = chunk
            .lines()
            .filter(|l| l.trim_start().starts_with("```"))
            .count();
        assert_eq!(
            fence_lines % 2,
            0,
            "chunk {idx} left an unclosed code fence:\n{chunk}"
        );
    }
    assert!(
        chunks[1].starts_with("```rust\n"),
        "reopened fence lost language tag: {}",
        chunks[1]
    );

    // 2. Markdown links are never split mid-link when a chunk boundary falls inside them.
    let link = "[Read the full architecture guide](https://example.com/docs/v2/architecture)";
    let doc =
        format!("Here is a quick summary before the link. {link} and a little trailing note.");
    let link_chunks = chunk_teams_markdown(&doc, 80, 24_000);
    assert!(
        link_chunks.iter().any(|c| c.contains(link)),
        "markdown link was split across chunks: {link_chunks:?}"
    );

    // 3. UTF-8 byte budget bounds multibyte emoji / CJK messages below Teams' ~28 KB limit.
    let emojis = "🚀 ".repeat(100); // 100 * 5 = 500 bytes, 200 chars
    let byte_chunks = chunk_teams_markdown(&emojis, 4000, 120);
    assert!(byte_chunks.len() >= 5);
    for c in &byte_chunks {
        assert!(
            c.len() <= 120,
            "chunk exceeded max_bytes: {} bytes",
            c.len()
        );
    }
}

#[test]
fn a_rate_limited_piece_waits_as_told_and_the_final_still_lands() {
    let r = rig(4000);
    r.feed(OutboundKind::StreamStart, "r0", "s", "Start");
    r.feed(OutboundKind::StreamUpdate, "r1", "s", "Start plus more");
    let t = now_ms() + 1_000;
    r.fake.fail_next(429, Some(5));
    for wait in [0, 1_000, 4_000] {
        r.handler.tick(t + wait);
    }
    assert_eq!(r.fake.posts().len(), 2, "Teams is not hammered");
    r.handler.tick(t + 5_000);
    assert_eq!(r.chat(), [("Start plus more".into(), true)]);
    r.feed(OutboundKind::StreamFinal, "r2", "s", "Start plus more.");
    assert_eq!(r.chat(), [("Start plus more.".into(), false)]);
}

#[test]
fn a_card_goes_under_what_was_streamed_and_an_empty_final_ends_it_as_it_is() {
    let r = rig(4000);
    r.feed(
        OutboundKind::StreamStart,
        "sc-0",
        "s-card",
        "Checking first",
    );
    let mut fin = params(OutboundKind::StreamFinal, "sc-f", Some("s-card"), "");
    fin.composed_ui = Some(ComposedUi {
        title: "Approve action?".into(),
        body: "Needs confirmation.".into(),
        facts: vec![],
        actions: vec![UiAction {
            id: "approve".into(),
            label: "Approve".into(),
            style: UiStyle::Primary,
            approval_digest: Some("dg-stream".into()),
        }],
    });
    r.handler.outbound(fin).unwrap();
    assert_eq!(r.chat()[0], ("Checking first".into(), false));
    let card = r.fake.posts().pop().unwrap();
    assert_eq!(
        card.body["attachments"][0]["contentType"],
        "application/vnd.microsoft.card.adaptive"
    );
    assert_eq!(r.hub.take_option(CONV, 1).unwrap().digest, "dg-stream");

    r.feed(OutboundKind::StreamStart, "sx-0", "s-end", "Partial");
    r.feed(
        OutboundKind::StreamUpdate,
        "sx-1",
        "s-end",
        "Partial answer",
    );
    r.feed(OutboundKind::StreamFinal, "sx-f", "s-end", "");
    assert_eq!(r.chat()[2], ("Partial answer".into(), false));

    // Nothing was ever shown, so there is nothing to end.
    r.feed(OutboundKind::StreamStart, "sy-0", "s-none", "**");
    r.feed(OutboundKind::StreamFinal, "sy-f", "s-none", "");
    assert_eq!(r.chat().len(), 3);
}

/// A sense that keeps what it sent in a file, and the one that starts after it dies.
struct Restarting {
    rig: Rig,
    dir: tempfile::TempDir,
}

impl Restarting {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut this = Self { rig: rig(40), dir };
        this.restart_from("live.json");
        this
    }

    /// A sense starts knowing only what `file` holds.
    fn restart_from(&mut self, file: &str) {
        let cfg = OutboundConfig {
            max_chars: 40,
            stream_every_ms: 0,
            ..OutboundConfig::default()
        };
        self.rig.handler = handler(&self.rig.hub, cfg, &self.rig.telemetry)
            .with_deliveries_file(Some(self.dir.path().join(file)));
    }

    /// The sense dies once Teams has taken its `n`th request from now, before it hears so: what
    /// its file held then is all the next one knows.
    fn dies_at(&self, n: usize) {
        let (live, then) = (
            self.dir.path().join("live.json"),
            self.dir.path().join("then.json"),
        );
        self.rig.fake.lose_answer(n, move || {
            let _ = std::fs::copy(live, then);
        });
    }

    fn send(&self, p: &OutboundParams) -> Result<String, RpcError> {
        let sent = self.rig.handler.outbound(p.clone());
        sent.map(|r| r.external_message_id)
    }
}

const SPLIT: &str = "The first part of a long answer.\n\nThe second part of a long answer.";
const WHOLE: &str = "The tide turns at noon, so leave by ten.";

fn lost_answer(text: &str, part: usize) {
    let mut r = Restarting::new();
    r.rig.fake.lose_answer(part, || {});
    let p = msg("k", text);
    let attempts = [r.send(&p), r.send(&p)];
    let posts = r.rig.fake.posts();
    let sent: Vec<_> = posts
        .iter()
        .map(|p| {
            assert_eq!(p.method, "POST");
            p.body["text"].as_str().unwrap()
        })
        .collect();
    assert_eq!(sent, text.split("\n\n").collect::<Vec<_>>(), "{attempts:?}");
    for attempt in attempts {
        let err = attempt.unwrap_err();
        assert_eq!(err.code, code::UNCONFIRMED);
        assert!(err.message.contains("may have arrived"), "{}", err.message);
    }
    r.restart_from("live.json");
    assert_eq!(r.send(&p).unwrap_err().code, code::UNCONFIRMED);
    assert_eq!(r.rig.fake.posts().len(), part);
    assert_eq!(r.rig.chat().len(), part);
}

#[test]
fn lost_answer_to_a_whole_message_does_not_repeat_it() {
    lost_answer(WHOLE, 1);
}

#[test]
fn lost_answer_to_a_later_part_does_not_repeat_either_part() {
    lost_answer(SPLIT, 2);
}

#[test]
fn a_lost_stream_open_does_not_open_again_or_swallow_new_words() {
    for first in [WHOLE, "The tide", "Checking"] {
        let r = rig(4000);
        r.fake.lose_answer(1, || {});
        r.feed(OutboundKind::StreamStart, "start", "s", first);
        r.feed(OutboundKind::StreamUpdate, "more", "s", WHOLE);
        r.handler.tick(now_ms() + 5_000);
        assert_eq!(r.fake.posts().len(), 1);
        let p = params(OutboundKind::StreamFinal, "end", Some("s"), WHOLE);
        for _ in 0..2 {
            let sent = r.handler.outbound(p.clone());
            if first == WHOLE {
                assert_eq!(err_of(sent).code, code::UNCONFIRMED);
                assert_eq!(r.chat(), [(WHOLE.into(), true)]);
            } else {
                sent.unwrap();
                assert_eq!(r.chat(), [(first.into(), true), (WHOLE.into(), false)]);
            }
        }
    }
}

#[test]
fn a_lost_opening_that_matches_a_whole_first_part_stops_the_split_reply() {
    let (first, second) = SPLIT.split_once("\n\n").unwrap();
    for (max_chars, max_bytes) in [(4000, 40), (40, 24_000)] {
        let r = rig_with(OutboundConfig {
            max_chars,
            max_bytes,
            ..OutboundConfig::default()
        });
        assert_eq!(
            sense_teams::chunk_teams_markdown(SPLIT, max_chars, max_bytes),
            [first, second]
        );
        r.fake.lose_answer(1, || {});
        r.feed(OutboundKind::StreamStart, "start", "s", first);
        let p = params(OutboundKind::StreamFinal, "final", Some("s"), SPLIT);
        let attempts = [r.handler.outbound(p.clone()), r.handler.outbound(p)];
        assert_eq!(r.chat(), [(first.into(), true)], "{attempts:?}");
        assert_eq!(r.fake.posts().len(), 1);
        for attempt in attempts {
            assert_eq!(err_of(attempt).code, code::UNCONFIRMED);
        }
    }
}

#[test]
fn an_empty_close_after_a_lost_opening_is_only_housekeeping() {
    let r = rig(4000);
    r.fake.lose_answer(1, || {});
    r.feed(OutboundKind::StreamStart, "start", "s", WHOLE);
    let close = params(OutboundKind::StreamFinal, "notice", Some("s"), "");
    for _ in 0..2 {
        let receipt = r.handler.outbound(close.clone()).unwrap();
        assert!(receipt.external_message_id.is_empty());
        assert!(receipt.other_message_ids.is_empty());
    }
    assert_eq!(r.fake.posts().len(), 1);
    assert_eq!(r.chat(), [(WHOLE.into(), true)]);
}

/// Teams answered and the sense knows; the host died or lost the receipt, and asks again.
#[test]
fn an_answer_the_host_lost_the_receipt_of_is_not_sent_again_after_a_restart() {
    let streamed = params(OutboundKind::StreamFinal, "k", Some("s1"), WHOLE);
    for (p, messages) in [(msg("k", "Hello."), 1), (msg("k", SPLIT), 2), (streamed, 1)] {
        let mut r = Restarting::new();
        if p.kind == OutboundKind::StreamFinal {
            r.rig
                .feed(OutboundKind::StreamStart, "k0", "s1", "The tide turns");
        }
        let first = r.send(&p).unwrap();
        let before = r.rig.fake.posts().len();
        r.restart_from("live.json");
        assert_eq!(r.send(&p).unwrap(), first);
        assert_eq!(r.rig.fake.posts().len(), before, "nothing sent again");
        assert_eq!(r.rig.chat().len(), messages);
    }
}

/// Teams took a message and the sense died before it heard so.
#[test]
fn a_message_that_may_have_landed_is_not_posted_twice_and_the_host_hears_so() {
    for (text, dies_at) in [("Hello.", 1), (SPLIT, 1), (SPLIT, 2)] {
        let mut r = Restarting::new();
        r.dies_at(dies_at);
        r.send(&msg("k", text)).unwrap_err();
        r.restart_from("then.json");
        for _ in 0..2 {
            assert_eq!(r.send(&msg("k", text)).unwrap_err().code, code::UNCONFIRMED);
        }
        assert_eq!(r.rig.chat().len(), dies_at, "{text}: no part twice");
    }
}

#[test]
fn a_split_message_teams_refused_part_of_goes_on_after_a_restart() {
    let mut r = Restarting::new();
    r.rig.fake.fail_next_after(1, 429);
    r.send(&msg("k", SPLIT)).unwrap_err();
    r.restart_from("live.json");
    r.send(&msg("k", SPLIT)).unwrap();
    let said: Vec<String> = r.rig.chat().into_iter().map(|(text, _)| text).collect();
    assert_eq!(said.join("\n\n"), SPLIT);
}

/// Dying before the stream's id is known leaves the words shown so far, and the answer comes
/// whole under them; after it, everything lands in the one message.
#[test]
fn a_streamed_answer_lands_once_when_the_sense_dies_while_writing_it() {
    let last = params(OutboundKind::StreamFinal, "k", Some("s1"), WHOLE);
    // The requests are the opening piece, the next one and the final.
    for dies_at in 1..=3 {
        let mut r = Restarting::new();
        r.dies_at(dies_at);
        r.rig
            .feed(OutboundKind::StreamStart, "k0", "s1", "The tide");
        if dies_at > 1 {
            r.rig
                .feed(OutboundKind::StreamUpdate, "k1", "s1", "The tide turns");
            r.rig.handler.tick(now_ms());
        }
        if dies_at > 2 {
            r.send(&last).unwrap_err();
        }
        assert!(r.dir.path().join("then.json").exists() || dies_at == 1);
        r.restart_from("then.json");
        r.send(&last).unwrap();
        r.send(&last).unwrap();
        let mut chat = r.rig.chat();
        if dies_at == 1 {
            assert_eq!(chat.remove(0), ("The tide".into(), true));
        }
        assert_eq!(chat, [(WHOLE.to_string(), false)], "died at {dies_at}");
    }
}

/// The turn is still writing when the sense comes back.
#[test]
fn a_stream_goes_on_in_its_message_after_a_restart() {
    let mut r = Restarting::new();
    r.rig
        .feed(OutboundKind::StreamStart, "k0", "s1", "The tide");
    r.restart_from("live.json");
    r.rig
        .feed(OutboundKind::StreamUpdate, "k1", "s1", "The tide turns at");
    assert_eq!(r.rig.chat(), [("The tide".to_string(), true)]);
    r.send(&params(OutboundKind::StreamFinal, "k", Some("s1"), WHOLE))
        .unwrap();
    assert_eq!(r.rig.chat(), [(WHOLE.to_string(), false)]);

    // An empty final has no words to close it with, so what is there stays.
    r.rig
        .feed(OutboundKind::StreamStart, "k2", "s2", "Checking");
    r.restart_from("live.json");
    r.send(&params(OutboundKind::StreamFinal, "k3", Some("s2"), ""))
        .unwrap();
    assert_eq!(r.rig.chat()[1].0, "Checking");
}

/// One shown twice still works; one that never came leaves nothing to answer.
#[test]
fn an_approval_card_that_may_not_have_landed_is_shown_again() {
    let mut card = msg("k", "");
    card.composed_ui = Some(ComposedUi {
        title: "Approval needed".into(),
        body: "Run the deploy".into(),
        facts: vec![],
        actions: vec![],
    });
    for restart in [false, true] {
        let mut r = Restarting::new();
        r.dies_at(1);
        assert_eq!(r.send(&card).unwrap_err().code, code::RETRYABLE);
        if restart {
            r.restart_from("then.json");
        }
        r.send(&card).unwrap();
        assert_eq!(r.rig.chat().len(), 2);
    }

    // A split attachment note precedes the card and is not itself an approval.
    card.attachments = vec![attachment("x", Some("file"), "text/plain", 10)];
    let mut r = Restarting::new();
    r.rig.fake.lose_answer(1, || {});
    let attempts = [r.send(&card), r.send(&card)];
    r.restart_from("live.json");
    let replay = r.send(&card);
    let posts = r.rig.fake.posts();
    assert!(posts[0].body.get("attachments").is_none());
    assert_eq!(posts.len(), 1, "{attempts:?}, {replay:?}");
    for attempt in attempts.into_iter().chain([replay]) {
        assert_eq!(attempt.unwrap_err().code, code::UNCONFIRMED);
    }
}

#[test]
fn a_record_that_cannot_be_read_or_kept_is_reported_and_messages_still_go_out() {
    let mut r = Restarting::new();
    std::fs::write(r.dir.path().join("broken.json"), "{").unwrap();
    r.restart_from("broken.json");
    assert_eq!(r.rig.events("deliveries_not_read").len(), 1);
    r.restart_from("broken.json/under-a-file.json");
    r.send(&msg("k", "Hello.")).unwrap();
    assert!(!r.rig.events("deliveries_not_saved").is_empty());
    assert_eq!(r.rig.chat().len(), 1);
}

/// Another machine of the agent opened a message with "Half an" and went quiet. This one has
/// never been in the chat.
fn taken_over(r: &Rig) -> (TeamsHandler, TakeOverParams) {
    r.feed(OutboundKind::StreamStart, "theirs", "there", "Half an");
    let here = handler(
        &Arc::new(Hub::new()),
        OutboundConfig::default(),
        &r.telemetry,
    );
    let asked = TakeOverParams {
        transport: "teams".into(),
        conversation_id: CONV.into(),
        route: json!({"service_url": r.fake.url, "bot_id": "28:bot-1", "user_id": "29:user-1"}),
        stream_id: "here".into(),
        message_id: Some("m1".into()),
    };
    (here, asked)
}

fn answers(here: &TeamsHandler, text: &str) {
    let first = params(OutboundKind::StreamStart, "p", Some("here"), "An");
    let shown = here.outbound(first).unwrap();
    assert_eq!(shown.external_message_id, "m1", "the next copy is told too");
    here.outbound(params(
        OutboundKind::StreamFinal,
        "mine",
        Some("here"),
        text,
    ))
    .unwrap();
}

#[test]
fn an_answer_taken_over_takes_the_place_of_what_the_other_machine_had_begun() {
    let r = rig(4000);
    let (here, asked) = taken_over(&r);
    let unknown = here.outbound(msg("k", "hello"));
    assert!(err_of(unknown).message.contains("service url"));
    here.take_over(asked).unwrap();
    answers(&here, "An answer of its own.");
    assert_eq!(r.chat(), [("An answer of its own.".to_string(), false)]);
}

#[test]
fn an_answer_that_had_arrived_after_all_is_replaced_not_doubled() {
    let r = rig(4000);
    let (here, asked) = taken_over(&r);
    r.feed(
        OutboundKind::StreamFinal,
        "whole",
        "there",
        "Half an answer.",
    );
    here.take_over(asked).unwrap();
    answers(&here, "An answer of its own.");
    assert_eq!(r.chat(), [("An answer of its own.".to_string(), false)]);
}

#[test]
fn a_chat_is_taken_over_only_where_a_bot_token_may_go() {
    let r = rig(4000);
    let (here, mut asked) = taken_over(&r);
    asked.route["service_url"] = json!("http://example.test");
    assert_eq!(here.take_over(asked).unwrap_err().code, code::TERMINAL);
    assert!(here.outbound(msg("k", "hello")).is_err());
}

#[test]
fn a_machine_that_slept_leaves_its_half_message_to_whoever_finished_it() {
    let r = rig(4000);
    let (here, asked) = taken_over(&r);
    let now = now_ms();
    r.handler.tick(now);
    here.take_over(asked).unwrap();
    answers(&here, "An answer of its own.");
    r.handler.tick(now + 200_000);
    r.handler.tick(now + 220_000);
    assert_eq!(r.chat(), [("An answer of its own.".to_string(), false)]);
}

/// The host restarted while it wrote in the message it had taken over, and its next try finished it.
#[test]
fn words_left_open_by_a_try_that_was_cut_off_do_not_come_back_over_the_answer() {
    let r = rig(4000);
    let (here, mut asked) = taken_over(&r);
    here.take_over(asked.clone()).unwrap();
    let first = params(OutboundKind::StreamStart, "p", Some("here"), "An");
    here.outbound(first).unwrap();
    asked.stream_id = "again".into();
    here.take_over(asked).unwrap();
    let whole = "The answer of the next try.";
    here.outbound(params(
        OutboundKind::StreamFinal,
        "mine",
        Some("again"),
        whole,
    ))
    .unwrap();
    let now = now_ms();
    for later in [20_000, 130_000, 200_000] {
        here.tick(now + later);
    }
    here.flush_all();
    assert_eq!(r.chat(), [(whole.to_string(), false)]);
}

fn who_is_in(r: &Rig, chat: &str) -> ActionResult {
    r.handler.execute_action(&ActionRequest {
        meta: HostMeta {
            nonce: "n".into(),
            seq: 1,
        },
        request_id: "r1".into(),
        action: ActionName::PlacePeople,
        args: json!({"conversation_id": chat}),
        deadline: 0,
    })
}

#[test]
fn a_chat_names_everyone_in_it_but_the_agent() {
    let r = rig(4000);
    let pages = "/v3/conversations/19%3Aconv-1%40thread.v2/pagedmembers?pageSize=500";
    let first = json!({"continuationToken": "a b", "members": [
        {"id": "28:bot-1", "name": "Agent"},
        {"id": "29:pat", "aadObjectId": "aad-pat", "name": "Pat Example", "tenantId": "t1"},
    ]});
    r.fake.serve_file(pages, first.to_string().as_bytes());
    // Half a list is no answer.
    assert_eq!(who_is_in(&r, CONV).status, ActionStatus::Error);
    let second = json!({"members": [{"id": "29:sam", "name": "Sam"}]});
    let next = format!("{pages}&continuationToken=a%20b");
    r.fake.serve_file(&next, second.to_string().as_bytes());
    let answer = who_is_in(&r, CONV).result.unwrap();
    assert_eq!(
        answer,
        json!({"people": [
            {"account": "aad-pat", "name": "Pat Example", "tenant_id": "t1"},
            {"account": "29:sam", "name": "Sam", "tenant_id": null},
        ]})
    );
}

#[test]
fn a_channel_and_an_unknown_chat_name_nobody() {
    let r = rig(4000);
    let channel = "19:room@thread.tacv2";
    r.hub.remember(channel, r.hub.conversation(CONV).unwrap());
    let thread = format!("{channel};messageid=1");
    r.hub.remember(&thread, r.hub.conversation(CONV).unwrap());
    for chat in [channel, &thread, "19:elsewhere@thread.v2"] {
        assert_eq!(who_is_in(&r, chat).status, ActionStatus::Error, "{chat}");
    }
    assert!(r.fake.requests.lock().unwrap().is_empty());
}
