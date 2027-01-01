//! A pause holds new calls, not answers or control of an existing call.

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
use sense_voice::{SENSE_ID, ShutdownSignal, TRANSPORT_PSTN, VoiceHandler};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

const CALLER: &str = "+15550101";
const T: Duration = Duration::from_secs(30);

struct Echo;

impl TurnRunner for Echo {
    fn run(&self, req: &TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
        TurnReply::Text(format!("You said {}.", req.text))
    }

    fn resume(&self, _: &str, _: &ApprovalDecision, _: &CancelToken) -> TurnReply {
        TurnReply::Silent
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

#[test]
fn a_paused_agent_answers_a_call_but_places_no_new_calls() {
    paused_call(false);
}

#[test]
fn a_paused_voice_answers_a_call_but_places_no_new_calls() {
    paused_call(true);
}

fn paused_call(voice_alone: bool) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("staging")).unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let mut config = HostConfig::new("testagent", MediaPolicy::new(&dir.path().join("staging")));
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
    let leg = Arc::new(RecordingCallControl::default());
    let handler = Arc::new(VoiceHandler::new(
        "https://voice.example.test",
        ReconnectConfig::default(),
        leg.clone(),
        Arc::new(NullSink),
        Arc::new(ShutdownSignal::default()),
    ));
    handler.register_call("CA1", TRANSPORT_PSTN, CALLER, Some("MZ1"));
    let h = host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        let h = h.clone();
        std::thread::spawn(move || h.serve_connection(host_end));
        Ok(plugin_end)
    };
    let client = SenseClient::start(
        ClientConfig::new(
            SENSE_ID,
            "tok-voice",
            Capabilities {
                actions: vec![ActionName::VoicePlaceCall.as_str().into()],
                ..Capabilities::default()
            },
        ),
        Arc::new(connector),
        handler.clone(),
        Arc::new(NullSink),
    );
    assert!(client.wait_connected(T));
    let (action_host, _) = MockHost::new("tok-voice", Limits::default(), true);
    let act = |action: ActionName, args: Value| {
        handler.execute_action(&ActionRequest {
            meta: action_host.meta(),
            request_id: action.as_str().into(),
            action,
            args,
            deadline: now_ms() + 60_000,
        })
    };
    let dial = || act(ActionName::VoicePlaceCall, json!({"to": "+15550155"}));
    let set_paused = |paused: bool, at: u64| {
        if voice_alone {
            store.set_flag("paused:voice", paused, at).unwrap();
            host.notify_sense_pause(SENSE_ID);
        } else {
            store.set_flag("paused", paused, at).unwrap();
            host.notify_pause(paused);
        }
        let effective = store.flag("paused").unwrap() || store.flag("paused:voice").unwrap();
        assert!(wait_until(T, || client.is_paused() == effective));
        let expected = if effective {
            code::TERMINAL
        } else {
            code::UNSUPPORTED
        };
        assert!(wait_until(T, || dial()
            .error
            .is_some_and(|e| e.code == expected)));
    };
    client.send_inbound(&says("m1", "one")).unwrap();
    assert!(wait_until(T, || leg.playback().len() == 1));
    set_paused(true, 100);
    assert_eq!(leg.playing("CA1").len(), 1, "a pause cut off the answer");
    handler.on_assistant_speech_done("CA1", &leg.playback()[0].response_id);

    let refused = dial().error.unwrap();
    assert_eq!(refused.code, code::TERMINAL);
    assert!(refused.message.contains("paused") && refused.message.contains("resume"));
    let other_pause = if voice_alone {
        "paused"
    } else {
        "paused:voice"
    };
    store.set_flag(other_pause, true, 150).unwrap();
    host.notify_pause(true);
    client.send_inbound(&says("m2", "two")).unwrap();
    assert!(wait_until(T, || leg.playback().len() == 2));
    assert!(host.wait_idle(T));
    assert!(leg.playback()[1].text.contains("two"));
    handler.on_assistant_speech_done("CA1", &leg.playback()[1].response_id);
    for (action, args) in [
        (
            ActionName::VoiceSendDtmf,
            json!({"call_id": "CA1", "digits": "1#"}),
        ),
        (
            ActionName::VoicePass,
            json!({"call_id": "CA1", "target": "+15550155", "warm_transfer": true}),
        ),
    ] {
        assert_eq!(act(action, args).status, ActionStatus::Ok);
    }
    std::thread::scope(|scope| {
        let ending = scope.spawn(|| {
            act(
                ActionName::VoiceEndCall,
                json!({"call_id": "CA1", "last_words": "Goodbye."}),
            )
        });
        assert!(wait_until(T, || leg.playback().len() == 3));
        handler.on_assistant_speech_done("CA1", &leg.playback()[2].response_id);
        assert_eq!(ending.join().unwrap().status, ActionStatus::Ok);
    });
    assert_eq!(leg.playback().len(), 3);
    assert_eq!(leg.playback()[2].text, "Goodbye.");
    set_paused(false, 200);
    assert_eq!(dial().error.unwrap().code, code::TERMINAL);
    store.set_flag(other_pause, false, 250).unwrap();
    host.notify_pause(false);
    assert!(wait_until(T, || !client.is_paused()));
    assert!(wait_until(T, || dial()
        .error
        .is_some_and(|e| e.code == code::UNSUPPORTED)));
    assert!(host.wait_idle(T));
    assert_eq!(leg.playback().len(), 3, "resume replayed an answer");
    let pause_flag = if voice_alone {
        "paused:voice"
    } else {
        "paused"
    };
    for (paused, at, expected) in [(true, 300, code::TERMINAL), (false, 400, code::UNSUPPORTED)] {
        store.set_flag(pause_flag, paused, at).unwrap();
        let id = host
            .request_action(
                SENSE_ID,
                ActionName::VoicePlaceCall,
                json!({"to": "+15550155"}),
            )
            .unwrap();
        assert_eq!(
            host.wait_action_result(&id, T).unwrap().error.unwrap().code,
            expected
        );
    }
    client.shutdown();
}
