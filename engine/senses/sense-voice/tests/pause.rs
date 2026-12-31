//! A pause during a call: what is being said is heard out, the caller is told once, and the rest
//! waits for the resume.

use crate::support::{RecordingCallControl, wait_until};
use ouro_arc::ArcStore;
use ouro_core::exec::{CancelToken, SystemClock, Trust};
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::{ExternalId, FriendRecord, StaticFriends};
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::runner::{ApprovalDecision, TurnReply, TurnRequest, TurnRunner};
use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionStatus, Capabilities, ClientConfig, ContentBlock,
    InboundParams, Limits, NullSink, SenseClient, SenseHandler, code, now_ms,
};
use ouro_voice_sense::reconnect::ReconnectConfig;
use sense_voice::{
    PAUSED_LINE, PromptDelivery, SENSE_ID, ShutdownSignal, TRANSPORT_PSTN, VoiceHandler,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

const CALLER: &str = "+15550101";
const T: Duration = Duration::from_secs(30);

/// Answers each message with its own words.
struct Echo;

impl TurnRunner for Echo {
    fn run(&self, req: &TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
        TurnReply::Text(format!("You said {}.", req.text))
    }

    fn resume(&self, _: &str, _: &ApprovalDecision, _: &CancelToken) -> TurnReply {
        TurnReply::Silent
    }
}

/// A call `CA1` with nothing said on it yet.
fn call() -> (Arc<RecordingCallControl>, Arc<VoiceHandler>) {
    let leg = Arc::new(RecordingCallControl::default());
    let handler = VoiceHandler::new(
        "https://voice.example.test",
        ReconnectConfig::default(),
        leg.clone(),
        Arc::new(NullSink),
        Arc::new(ShutdownSignal::default()),
    );
    handler.register_call("CA1", TRANSPORT_PSTN, CALLER, Some("MZ1"));
    (leg, Arc::new(handler))
}

fn said(leg: &RecordingCallControl) -> Vec<String> {
    leg.playback().into_iter().map(|p| p.text).collect()
}

/// The caller hears whatever is playing to its end.
fn hear_out(leg: &RecordingCallControl, handler: &VoiceHandler) {
    for playing in leg.playing("CA1") {
        handler.on_assistant_speech_done("CA1", &playing.response_id);
    }
}

fn says(key: &str, text: &str) -> InboundParams {
    InboundParams {
        idempotency_key: key.into(),
        transport: TRANSPORT_PSTN.into(),
        conversation_id: "CA1".into(),
        thread_id: None,
        sender_external_id: CALLER.into(),
        sent_at: now_ms(),
        content_blocks: vec![ContentBlock::Text { text: text.into() }],
        attachments: vec![],
        transport_meta: json!({}),
    }
}

/// Paused with the whole agent or by itself, voice tells the caller once and keeps the answer.
#[test]
fn a_pause_during_a_call_is_told_once_and_the_answer_comes_at_the_resume() {
    for voice_alone in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("staging")).unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let mut config =
            HostConfig::new("testagent", MediaPolicy::new(&dir.path().join("staging")));
        let phone = TransportBinding {
            transport: TRANSPORT_PSTN.into(),
            trust_ceiling: Trust::Friend,
        };
        config.senses = vec![SenseBinding::new(SENSE_ID, "tok-voice", vec![phone], true)];
        let caller = FriendRecord {
            admission_state: None,
            kind: Some("human".into()),
            id: "carol".into(),
            name: "carol".into(),
            trust_level: Trust::Friend,
            external_ids: vec![ExternalId {
                provider: TRANSPORT_PSTN.into(),
                external_id: CALLER.into(),
                tenant_id: None,
            }],
        };
        let host = Host::new(HostParts {
            config,
            store: store.clone(),
            friends: Arc::new(StaticFriends(vec![caller])),
            runner: Arc::new(Echo),
            clock: Arc::new(SystemClock),
            telemetry: Arc::new(NullSink),
        });
        let (leg, handler) = call();
        let h = host.clone();
        let connector = move || -> std::io::Result<Connection> {
            let (plugin_end, host_end) = duplex();
            let h = h.clone();
            std::thread::spawn(move || h.serve_connection(host_end));
            Ok(plugin_end)
        };
        let client = SenseClient::start(
            ClientConfig::new(SENSE_ID, "tok-voice", Capabilities::default()),
            Arc::new(connector),
            handler.clone(),
            Arc::new(NullSink),
        );
        assert!(client.wait_connected(T));
        let set_paused = |paused: bool, at: u64| {
            if voice_alone {
                store.set_flag("paused:voice", paused, at).unwrap();
                host.notify_sense_pause(SENSE_ID, paused);
            } else {
                store.set_flag("paused", paused, at).unwrap();
                host.notify_pause(paused);
            }
            assert!(wait_until(T, || client.is_paused() == paused));
        };

        client.send_inbound(&says("m1", "one")).unwrap();
        assert!(wait_until(T, || said(&leg).len() == 1), "{:?}", said(&leg));
        set_paused(true, 100);
        assert_eq!(leg.playing("CA1").len(), 1, "it was cut off");
        hear_out(&leg, &handler);
        client.send_inbound(&says("m2", "two")).unwrap();
        assert!(wait_until(T, || said(&leg).len() == 2), "{:?}", said(&leg));
        hear_out(&leg, &handler);
        // Long enough for the host to offer the answer again.
        std::thread::sleep(Duration::from_millis(2_500));
        assert_eq!(said(&leg)[1..], [PAUSED_LINE], "alone: {voice_alone}");

        set_paused(false, 200);
        assert!(wait_until(T, || said(&leg).len() == 3), "{:?}", said(&leg));
        assert!(host.wait_idle(T));
        assert!(said(&leg)[2].contains("two"), "{:?}", said(&leg));
        assert_eq!(said(&leg).len(), 3);
        client.shutdown();
    }
}

#[test]
fn a_paused_line_the_caller_did_not_hear_is_said_again() {
    let (leg, handler) = call();
    handler.pause(true);
    let unheard = |item: &str| {
        handler.on_caller_speech("CA1", item, None);
        handler.on_transcription_failed("CA1", item, 1).unwrap();
        said(&leg).len()
    };
    assert_eq!(unheard("item-1"), 1);
    // They talk over it.
    assert_eq!(unheard("item-2"), 2);
    // It breaks off.
    let line = leg.playing("CA1").remove(0).response_id;
    handler.on_assistant_speech_cut_short("CA1", &line);
    assert_eq!(unheard("item-3"), 3);
    hear_out(&leg, &handler);
    assert_eq!(unheard("item-4"), 3);
    assert!(said(&leg).iter().all(|line| line == PAUSED_LINE));
}

#[test]
fn a_paused_call_can_be_ended_but_starts_nothing_new() {
    let (host, _connector) = MockHost::new("tok-voice", Limits::default(), true);
    let (leg, handler) = call();
    let act = |action: ActionName, args: Value| {
        let request = ActionRequest {
            meta: host.meta(),
            request_id: action.as_str().into(),
            action,
            args,
            deadline: now_ms() + 60_000,
        };
        handler.execute_action(&request)
    };
    handler.pause(true);
    for (action, args) in [
        (ActionName::VoicePlaceCall, json!({"to": "+15550155"})),
        (
            ActionName::VoiceSendDtmf,
            json!({"call_id": "CA1", "digits": "1#"}),
        ),
        (
            ActionName::VoicePass,
            json!({"call_id": "CA1", "target": "+15550155", "warm_transfer": true}),
        ),
    ] {
        // Not retryable: the daemon would take a call it refused for one that may have rung.
        let refused = act(action, args).error.unwrap();
        assert_eq!(refused.code, code::TERMINAL, "{refused:?}");
        assert!(refused.message.contains("paused"), "{refused:?}");
    }
    assert!(leg.events().is_empty(), "{:?}", leg.events());

    handler.on_caller_speech("CA1", "item-1", None);
    let unheard = handler.on_transcription_failed("CA1", "item-1", 1).unwrap();
    assert_eq!(unheard.delivery, PromptDelivery::Held { reason: "paused" });
    hear_out(&leg, &handler);
    let words = json!({"call_id": "CA1", "last_words": "Goodbye."});
    let open = act(ActionName::VoiceEndCall, words).error.unwrap();
    assert!(open.message.contains("a pause held your last words"));
    assert_eq!(said(&leg), [PAUSED_LINE]);

    // Each pause is told anew.
    handler.pause(false);
    handler.pause(true);
    handler.on_caller_speech("CA1", "item-2", None);
    handler.on_transcription_failed("CA1", "item-2", 2).unwrap();
    assert_eq!(said(&leg), [PAUSED_LINE, PAUSED_LINE]);
    hear_out(&leg, &handler);

    let ended = act(ActionName::VoiceEndCall, json!({"call_id": "CA1"}));
    assert_eq!(ended.status, ActionStatus::Ok);
    assert!(leg.events().iter().any(|e| e.starts_with("hangup:")));
}
