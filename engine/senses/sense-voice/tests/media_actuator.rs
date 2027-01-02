//! The voice sense is honest about its media actuator. Without one it refuses calls, advertises
//! no realtime voice, reports `needs_config`, and answers every voice effect with an explicit
//! `unavailable` error. With a loopback leg, synthetic caller audio reaches the model, replies
//! play exactly as sent, and a barge-in stops playback at once.

use crate::support::{
    RecordingCallControl, RefusingAddress, media_frame, recv_response, twiml_token, voiced_frames,
    wait_until,
};
use ouro_sense_sdk::testing::{MockConnector, MockHost};
use ouro_sense_sdk::{
    ActionAuthorize, ActionName, ActionRequest, ActionStatus, Decision, Frame, HealthStatus,
    InboundParams, Limits, MemorySink, NullSink, OutboundKind, OutboundParams, RpcError,
    SenseHandler, TelemetrySink, code, method, now_ms,
};
use ouro_voice_sense::auth::{CallDirection, CallTokenClaims, CallTokenPurpose, mint_call_token};
use ouro_voice_sense::control::voice_action_capabilities;
use ouro_voice_sense::reconnect::{LinkState, ReconnectConfig};
use sense_voice::realtime::{RealtimeEventOutcome, handle_realtime_event};
use sense_voice::twilio::{
    MediaFrameOutcome, compute_twilio_signature, handle_media_stream_frame, stream_failure_twiml,
};
use sense_voice::{
    CallControlSink, NO_MEDIA_ACTUATOR, ShutdownSignal, TRANSPORT_PSTN, UnconfiguredCallControl,
    VoiceConfig, VoiceHandler, VoiceSense,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const TWILIO_SECRET: &str = "twilio-secret-key";
const BASE_URL: &str = "https://voice.example.test";
const WAIT: Duration = Duration::from_secs(60);

fn config(audio_root: &Path) -> VoiceConfig {
    VoiceConfig::new(
        "assistant",
        "127.0.0.1:0",
        BASE_URL,
        TWILIO_SECRET,
        audio_root.to_path_buf(),
    )
}

fn outbound(host: &MockHost, call_id: &str, key: &str, text: &str) -> OutboundParams {
    OutboundParams {
        asked_by: None,
        meta: host.meta(),
        idempotency_key: key.into(),
        transport: TRANSPORT_PSTN.into(),
        conversation_id: call_id.into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: text.into(),
        composed_ui: None,
        attachments: vec![],
    }
}

/// The receipt for sending `reply` again.
fn recv_repeat(host: &MockHost, reply: &OutboundParams, id: u64) -> Value {
    let again = OutboundParams {
        meta: host.meta(),
        ..reply.clone()
    };
    assert!(host.push(method::OUTBOUND, &again, Some(id)));
    recv_response(host, id, WAIT).unwrap()
}

fn action(host: &MockHost, request_id: &str, name: ActionName, args: Value) -> ActionRequest {
    ActionRequest {
        meta: host.meta(),
        request_id: request_id.into(),
        action: name,
        args,
        deadline: now_ms() + 60_000,
    }
}

fn call_control_actions(call_id: &str) -> Vec<(ActionName, Value)> {
    vec![
        (
            ActionName::VoiceEndCall,
            json!({"call_id": call_id, "reason": "done"}),
        ),
        (
            ActionName::VoicePass,
            json!({"call_id": call_id, "target": "+15550155", "warm_transfer": true}),
        ),
        (
            ActionName::VoiceSendDtmf,
            json!({"call_id": call_id, "digits": "1#"}),
        ),
        (ActionName::ResponseCancel, json!({"call_id": call_id})),
    ]
}

/// The next `sense.action_result` the plugin sends.
fn action_result(host: &MockHost) -> Value {
    let Some(Frame::Notification { params, .. }) = host.recv_method(method::ACTION_RESULT, WAIT)
    else {
        panic!("no action result");
    };
    params
}

/// `GET /health` as (HTTP status, JSON body).
fn get_health(listen: SocketAddr) -> (u16, Value) {
    let resp = match ureq::get(&format!("http://{listen}/health")).call() {
        Ok(resp) | Err(ureq::Error::Status(_, resp)) => resp,
        Err(e) => panic!("GET /health failed: {e}"),
    };
    let status = resp.status();
    (
        status,
        serde_json::from_str(&resp.into_string().unwrap()).unwrap(),
    )
}

/// Posts a Twilio-signed `/incoming` call webhook and returns the TwiML answer.
fn signed_incoming(listen: SocketAddr, call_sid: &str, from: &str) -> String {
    let form = [("CallSid", call_sid), ("From", from), ("To", "+15550199")];
    let params: BTreeMap<String, String> = form
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    let sig = compute_twilio_signature(TWILIO_SECRET, &format!("{BASE_URL}/incoming"), &params);
    ureq::post(&format!("http://{listen}/incoming"))
        .set("X-Twilio-Signature", &sig)
        .send_form(&form)
        .unwrap()
        .into_string()
        .unwrap()
}

fn caller_words(key: &str) -> InboundParams {
    InboundParams {
        idempotency_key: key.into(),
        transport: TRANSPORT_PSTN.into(),
        conversation_id: "CA-LOST".into(),
        thread_id: None,
        sender_external_id: "+15550142".into(),
        sent_at: now_ms(),
        content_blocks: vec![],
        attachments: vec![],
        transport_meta: json!({}),
    }
}

/// A sense with no actuator, its log, and how many times a name is in it.
fn sense_on(
    host: MockConnector,
    audio_root: &Path,
) -> (VoiceSense, Arc<MemorySink>, impl Fn(&str) -> usize + use<>) {
    let telemetry = Arc::new(MemorySink::default());
    let sense = VoiceSense::start(
        config(audio_root),
        "tok-voice",
        Arc::new(host),
        Arc::new(UnconfiguredCallControl::default()),
        Arc::clone(&telemetry) as Arc<dyn TelemetrySink>,
    )
    .unwrap();
    assert!(sense.client().wait_connected(WAIT));
    let log = Arc::clone(&telemetry);
    let logged = move |name: &str| log.names().iter().filter(|n| *n == name).count();
    (sense, telemetry, logged)
}

/// The connection drops while the host has a caller's words but hasn't answered, and takes a
/// moment to come back. What they said before and during that arrives once it does, in order.
#[test]
fn a_callers_words_outlast_a_dropped_connection() {
    let audio_dir = tempfile::tempdir().unwrap();
    let (host, connector) = MockHost::new("tok-voice", Limits::default(), false);
    let doors = connector.share();
    let (sense, _telemetry, logged) = sense_on(connector, audio_dir.path());
    let next = || {
        let Some(Frame::Request { id, params, .. }) = host.recv_method(method::INBOUND, WAIT)
        else {
            panic!("the words must reach the host");
        };
        (id, params["idempotency_key"].as_str().unwrap().to_string())
    };
    let deliver = |key: &str| {
        sense.handler().deliver(sense.client(), &caller_words(key));
    };

    deliver("one");
    assert_eq!(next().1, "one");
    MockHost::refuse_next(&doors, 1);
    host.drop_connection();
    deliver("two");
    deliver("three");
    for key in ["one", "two", "three"] {
        let (id, got) = next();
        assert_eq!(got, key);
        assert!(host.answer(id, &json!({"accepted": true, "duplicate": false, "seq": 1})));
    }
    // Once unanswered, then each one answered.
    let sent = || sense.client().counters().get("inbound_sent").copied();
    assert!(wait_until(WAIT, || sent() >= Some(4)));
    sense.stop();
    assert!(
        host.recv_method(method::INBOUND, Duration::from_millis(100))
            .is_none()
    );
    assert_eq!(logged("inbound_refused"), 0);
}

/// The host restarts while it has yet to answer for what a caller said, and the sense stops or is
/// killed before it is back. The next start hands the words over, in order and once.
#[test]
fn a_callers_words_outlast_a_restart_of_the_sense() {
    let (stopped, killed) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (host, connector) = MockHost::new("tok-voice", Limits::default(), false);
    let doors = connector.share();
    let (sense, _telemetry, logged) = sense_on(connector, stopped.path());
    for key in ["taken", "one", "two"] {
        sense.handler().deliver(sense.client(), &caller_words(key));
    }
    let Some(Frame::Request { id, .. }) = host.recv_method(method::INBOUND, WAIT) else {
        panic!("the words must reach the host");
    };
    assert!(host.answer(id, &json!({"accepted": true, "duplicate": false, "seq": 1})));
    assert!(host.recv_method(method::INBOUND, WAIT).is_some());
    MockHost::refuse_next(&doors, 1000);
    host.drop_connection();
    assert!(wait_until(WAIT, || logged("inbound_waiting") > 0));
    // What a kill would leave at this moment, with a file it can't read beside it.
    let left = killed.path().join("unreached");
    std::fs::create_dir(&left).unwrap();
    std::fs::copy(
        stopped.path().join("unreached/CALOST.json"),
        left.join("CALOST.json"),
    )
    .unwrap();
    std::fs::write(left.join("CABROKEN.json"), "[{").unwrap();
    sense.stop();
    assert_eq!(logged("inbound_left"), 2);
    assert_eq!(logged("inbound_refused"), 0);

    for (folder, unreadable) in [(stopped.path(), 0), (killed.path(), 1)] {
        for expected in [vec!["one", "two"], vec![]] {
            let (host, connector) = MockHost::new("tok-voice", Limits::default(), true);
            let (sense, _telemetry, logged) = sense_on(connector, folder);
            for key in expected {
                let Some(Frame::Request { params, .. }) = host.recv_method(method::INBOUND, WAIT)
                else {
                    panic!("the words must reach the host");
                };
                assert_eq!(params["idempotency_key"], key);
            }
            let more = host.recv_method(method::INBOUND, Duration::from_millis(300));
            assert!(more.is_none(), "{more:?}");
            assert_eq!(logged("unreached_not_read"), unreadable);
            sense.stop();
        }
    }
}

#[test]
fn without_a_media_actuator_calls_are_refused_and_every_voice_effect_is_unavailable() {
    let audio_dir = tempfile::tempdir().unwrap();
    let cfg = config(audio_dir.path());
    let limits = Limits {
        heartbeat_interval_ms: 200,
        ..Limits::default()
    };
    let (host, connector) = MockHost::new("tok-voice", limits, true);
    let telemetry = Arc::new(MemorySink::default());
    let sense = VoiceSense::start(
        cfg.clone(),
        "tok-voice",
        Arc::new(connector),
        Arc::new(UnconfiguredCallControl::default()),
        Arc::clone(&telemetry) as Arc<dyn TelemetrySink>,
    )
    .unwrap();
    assert!(sense.client().wait_connected(WAIT));
    let listen = sense.local_addr().unwrap();
    let handler = sense.handler();
    assert!(!handler.is_media_live());
    assert!(telemetry.names().iter().any(|n| n == "media_unconfigured"));

    // The handshake promises no realtime voice and no call-control actions.
    let hello = host.handshakes.lock().unwrap().recv_timeout(WAIT).unwrap();
    assert!(!hello.capabilities.voice_realtime);
    assert!(hello.capabilities.actions.is_empty());

    // The host's heartbeats say `needs_config` and name what is missing.
    let mut heard = None;
    assert!(wait_until(WAIT, || {
        if let Some(Frame::Notification { params, .. }) =
            host.recv_method(method::HEALTH, Duration::from_millis(500))
            && params["status"] == "needs_config"
        {
            heard = params["detail"].as_str().map(str::to_string);
        }
        heard.is_some()
    }));
    assert!(heard.unwrap().starts_with(NO_MEDIA_ACTUATOR));
    let (status, detail) = sense.client().health();
    assert_eq!(status, HealthStatus::NeedsConfig);
    assert!(detail.unwrap().starts_with(NO_MEDIA_ACTUATOR));

    // `/health` says the same over HTTP: 503, no actuator, nothing advertised.
    let (code_http, health) = get_health(listen);
    assert_eq!(code_http, 503);
    assert_eq!(health["ok"], false);
    assert_eq!(health["status"], "needs_config");
    assert_eq!(health["media_actuator"], Value::Null);
    assert_eq!(health["voice_realtime"], false);
    assert_eq!(health["actions"], json!([]));
    assert_eq!(health["active_calls"], 0);
    assert!(health["instance"].as_str().is_some_and(|i| !i.is_empty()));
    assert!(
        health["detail"]
            .as_str()
            .unwrap()
            .starts_with(NO_MEDIA_ACTUATOR)
    );

    // A signed Twilio call hears the failure line and is hung up; nothing is admitted.
    let twiml = signed_incoming(listen, "CA100", "+15550101");
    assert_eq!(twiml, stream_failure_twiml());
    assert_eq!(sense.pending().len(), 0);
    assert!(telemetry.events().iter().any(|e| e.name == "call_refused"
        && e.attrs["transport"] == TRANSPORT_PSTN
        && e.attrs["reason"] == "no_live_media_actuator"));

    // A Media Streams `start` cannot admit a call either, even with a valid single-use token.
    let token = mint_call_token(
        TWILIO_SECRET.as_bytes(),
        &CallTokenClaims {
            purpose: CallTokenPurpose::Stream,
            agent_id: "assistant".into(),
            call_id: "CA101".into(),
            direction: CallDirection::Inbound,
            expires_at_ms: now_ms() + 60_000,
            nonce: "nonce-ca101".into(),
        },
    )
    .unwrap();
    let start = json!({"event": "start", "start": {
        "callSid": "CA101", "streamSid": "MZ101", "customParameters": {"OuroToken": token}
    }});
    let mut active = None;
    assert_eq!(
        handle_media_stream_frame(
            &start,
            &cfg,
            sense.pending(),
            handler,
            Some(sense.client()),
            &mut active,
            now_ms()
        ),
        MediaFrameOutcome::Rejected("no_live_media_actuator")
    );
    assert_eq!(active, None);

    assert_eq!(handler.active_calls(), 0);

    // Put a call in place directly, as a bridge would after admission, to prove every effect on
    // it is refused instead of faked.
    handler.register_call("CA-DIRECT", TRANSPORT_PSTN, "+15550101", Some("MZ-DIRECT"));

    // Outbound speech over the protocol: an explicit `unavailable` error, never a receipt.
    let speak = outbound(&host, "CA-DIRECT", "speak-1", "Hello, are you there?");
    assert!(host.push(method::OUTBOUND, &speak, Some(71)));
    let err = recv_response(&host, 71, WAIT).unwrap_err();
    assert_eq!(err.code, code::UNSUPPORTED);
    assert_eq!(
        err.message,
        format!("voice speech unavailable: {NO_MEDIA_ACTUATOR}")
    );
    assert_eq!(err.data.as_ref().unwrap()["unavailable"], true);

    // Call control over the protocol is refused at once: the actions are not declared, so
    // nobody is asked to authorize a hangup or transfer that could not happen.
    for (i, (name, args)) in call_control_actions("CA-DIRECT").into_iter().enumerate() {
        let request_id = format!("act-{i}");
        assert!(host.push(
            method::ACTION_REQUEST,
            &action(&host, &request_id, name, args),
            None
        ));
        let result = action_result(&host);
        assert_eq!(result["request_id"], request_id.as_str());
        assert_eq!(result["status"], "error");
        assert_eq!(result["error"]["code"], code::UNSUPPORTED);
    }

    // The handler refuses the same effects as unavailable and leaves the call where it was.
    for (name, args) in call_control_actions("CA-DIRECT") {
        let result = handler.execute_action(&action(&host, "direct", name, args));
        assert_eq!(result.status, ActionStatus::Error);
        assert_eq!(result.result, None);
        let err = result.error.unwrap();
        assert_eq!(err.code, code::UNSUPPORTED);
        assert_eq!(
            err.message,
            format!("{} unavailable: {NO_MEDIA_ACTUATOR}", name.as_str())
        );
    }
    assert_eq!(
        handler.caller_external_id("CA-DIRECT").as_deref(),
        Some("+15550101")
    );

    // Even with no actuator, the agent hears that the words couldn't be written down. Nobody
    // tries a canned spoken recovery.
    let failed = json!({"type": "conversation.item.input_audio_transcription.failed"});
    let outcome = handle_realtime_event(
        "CA-DIRECT",
        &failed,
        handler,
        Some(sense.client()),
        now_ms(),
    );
    let RealtimeEventOutcome::TranscriptForwarded(text) = outcome else {
        panic!("the agent should hear that it failed");
    };
    assert!(text.contains("couldn't be written down"));
    assert!(!text.contains("transfer") && !text.contains("repeat"));

    // Caller audio has nowhere to go. That is reported once, not once per 20 ms frame.
    for frame in voiced_frames(3, 2_000.0) {
        handler.on_inbound_mulaw("CA-DIRECT", &frame, 20, now_ms());
    }
    let not_forwarded = telemetry
        .events()
        .into_iter()
        .filter(|e| e.name == "caller_audio_not_forwarded")
        .collect::<Vec<_>>();
    assert_eq!(not_forwarded.len(), 1);
    assert_eq!(not_forwarded[0].attrs["call_id"], "CA-DIRECT");

    handler.end_call("CA-DIRECT");
    sense.stop();
}

#[test]
fn with_a_loopback_leg_caller_audio_reaches_the_model_and_barge_in_stops_playback_at_once() {
    let audio_dir = tempfile::tempdir().unwrap();
    let cfg = config(audio_dir.path());
    let limits = Limits {
        heartbeat_interval_ms: 200,
        ..Limits::default()
    };
    let (host, connector) = MockHost::new("tok-voice", limits, true);
    let leg = Arc::new(RecordingCallControl::default());
    let sense = VoiceSense::start(
        cfg.clone(),
        "tok-voice",
        Arc::new(connector),
        Arc::clone(&leg) as Arc<dyn CallControlSink>,
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(WAIT));
    let listen = sense.local_addr().unwrap();
    let handler = sense.handler();
    let client = Some(sense.client());

    // With a live leg the sense advertises realtime voice and its actions, and is healthy.
    let hello = host.handshakes.lock().unwrap().recv_timeout(WAIT).unwrap();
    assert!(hello.capabilities.voice_realtime);
    assert_eq!(hello.capabilities.actions, voice_action_capabilities());
    let (code_http, health) = get_health(listen);
    assert_eq!(code_http, 200);
    assert_eq!(health["ok"], true);
    assert_eq!(health["status"], "ready");
    assert_eq!(health["media_actuator"], "loopback");
    assert_eq!(health["voice_realtime"], true);
    assert_eq!(health["actions"], json!(voice_action_capabilities()));
    assert_eq!(health["detail"], Value::Null);
    assert_eq!(sense.client().health().0, HealthStatus::Ready);

    // A signed Twilio call is admitted through its single-use stream token.
    let twiml = signed_incoming(listen, "CA900", "+15550101");
    let start = json!({"event": "start", "start": {
        "callSid": "CA900", "streamSid": "MZ900",
        "customParameters": {"OuroToken": twiml_token(&twiml)}
    }});
    let mut active = None;
    let mut media = |frame: &Value| {
        handle_media_stream_frame(
            frame,
            &cfg,
            sense.pending(),
            handler,
            client,
            &mut active,
            now_ms(),
        )
    };
    assert!(matches!(media(&start), MediaFrameOutcome::Admitted { .. }));
    // The host hears that the call connected, so the agent can greet the caller.
    let Some(Frame::Request { params, .. }) = host.recv_method(method::INBOUND, WAIT) else {
        panic!("the host must hear the call connect");
    };
    assert_eq!(params["content_blocks"][0]["text"], "[call connected]");
    assert_eq!(params["sender_external_id"], "+15550101");
    assert_eq!(params["transport_meta"]["dialed_line"], "+15550199");
    assert_eq!(get_health(listen).1["active_calls"], 1);
    // And its heartbeat says so, which is what keeps an update from cutting the call off.
    let told = std::time::Instant::now();
    loop {
        let Some(Frame::Notification { params, .. }) = host.recv_method(method::HEALTH, WAIT)
        else {
            panic!("the host must hear the call is on");
        };
        if params["live"] == 1 {
            break;
        }
        assert!(told.elapsed() < WAIT, "{params}");
    }

    // Synthetic caller speech reaches the model leg byte for byte, in order.
    let question = voiced_frames(10, 9_000.0);
    for frame in &question {
        assert_eq!(media(&media_frame(frame)), MediaFrameOutcome::Noop);
    }
    let heard = leg.caller_audio("CA900");
    assert_eq!(
        heard.iter().map(|c| c.seq).collect::<Vec<_>>(),
        (1..=10).collect::<Vec<u64>>()
    );
    assert_eq!(
        heard
            .iter()
            .flat_map(|c| c.bytes.clone())
            .collect::<Vec<u8>>(),
        question.concat()
    );

    // The model's transcript of it reaches the host as `sense.inbound` from the caller.
    let said = json!({
        "type": "conversation.item.input_audio_transcription.completed",
        "item_id": "item-1",
        "transcript": "What time do you open?"
    });
    assert_eq!(
        handle_realtime_event("CA900", &said, handler, client, now_ms()),
        RealtimeEventOutcome::TranscriptForwarded("What time do you open?".into())
    );
    let Some(Frame::Request { params, .. }) = host.recv_method(method::INBOUND, WAIT) else {
        panic!("the transcript must reach the host");
    };
    assert_eq!(params["conversation_id"], "CA900");
    assert_eq!(params["sender_external_id"], "+15550101");
    assert_eq!(
        params["content_blocks"][0]["text"],
        "What time do you open?"
    );

    // The reply plays on the leg exactly as the host sent it.
    let reply = outbound(&host, "CA900", "speak-1", "We open at nine.");
    assert!(host.push(method::OUTBOUND, &reply, Some(80)));
    let receipt = recv_response(&host, 80, WAIT).unwrap();
    assert_eq!(receipt["external_message_id"], "resp:speak-1");
    let playing = leg.playing("CA900");
    assert_eq!(playing.len(), 1);
    assert_eq!(playing[0].response_id, "resp:speak-1");
    assert_eq!(playing[0].text, "We open at nine.");

    // The caller talks over it. As soon as the model hears them the reply stops (Realtime
    // `response.cancel` and Twilio `clear`) and the host hears `sense.barge_in`.
    let talks_over = || {
        let started = json!({"type": "input_audio_buffer.speech_started", "item_id": "item-2"});
        matches!(
            handle_realtime_event("CA900", &started, handler, client, now_ms()),
            RealtimeEventOutcome::BargeInSent(_)
        )
    };
    assert!(talks_over());
    assert!(
        leg.playing("CA900").is_empty(),
        "playback must stop at once"
    );
    let events = leg.events();
    assert!(
        events.iter().any(|e| e == "cancel:CA900:resp:speak-1"),
        "{events:?}"
    );
    assert!(
        events.iter().any(|e| e == "clear:CA900:MZ900"),
        "{events:?}"
    );
    let Some(Frame::Notification { params, .. }) = host.recv_method(method::BARGE_IN, WAIT) else {
        panic!("the host must hear the barge-in");
    };
    assert_eq!(params["call_id"], "CA900");
    assert_eq!(params["transport"], TRANSPORT_PSTN);

    // The host answers the barge-in by cancelling the turn. That `response.cancel` leaves the
    // floor with the caller, so a reply sent now is held until their words are transcribed.
    let cancel = action(
        &host,
        "cancel-1",
        ActionName::ResponseCancel,
        json!({"call_id": "CA900"}),
    );
    assert!(host.push(method::ACTION_REQUEST, &cancel, None));
    assert_eq!(action_result(&host)["status"], "ok");
    let early = outbound(&host, "CA900", "speak-2", "Yes, on Sundays too.");
    assert!(host.push(method::OUTBOUND, &early, Some(81)));
    let held = recv_response(&host, 81, WAIT).unwrap_err();
    assert_eq!(held.code, code::RETRYABLE);
    assert!(
        held.message.contains("caller_has_floor"),
        "{}",
        held.message
    );
    assert!(leg.playing("CA900").is_empty());

    let follow_up = json!({
        "type": "conversation.item.input_audio_transcription.completed",
        "item_id": "item-2",
        "transcript": "Are you open on Sunday?"
    });
    assert!(matches!(
        handle_realtime_event("CA900", &follow_up, handler, client, now_ms()),
        RealtimeEventOutcome::TranscriptForwarded(_)
    ));
    assert!(host.recv_method(method::INBOUND, WAIT).is_some());
    assert!(host.push(method::OUTBOUND, &early, Some(82)));
    assert_eq!(
        recv_response(&host, 82, WAIT).unwrap()["external_message_id"],
        "resp:speak-2"
    );
    let playing = leg.playing("CA900");
    assert_eq!(playing.len(), 1);
    assert_eq!(playing[0].text, "Yes, on Sundays too.");
    let first = recv_repeat(&host, &early, 90);

    // When the reply is done, a leg that fails to play the next one returns that failure, not
    // a receipt, and frees the floor so the retry plays.
    let played = json!({"event": "mark", "mark": {"name": "resp:speak-2"}});
    assert_eq!(
        media(&played),
        MediaFrameOutcome::Played {
            call_id: "CA900".into(),
            response_id: "resp:speak-2".into()
        }
    );
    leg.fail_next_speech(RpcError::new(
        code::RETRYABLE,
        "loopback leg dropped the reply",
    ));
    let last = outbound(&host, "CA900", "speak-3", "Anything else?");
    assert!(host.push(method::OUTBOUND, &last, Some(83)));
    let failed = recv_response(&host, 83, WAIT).unwrap_err();
    assert_eq!(failed.code, code::RETRYABLE);
    assert_eq!(failed.message, "loopback leg dropped the reply");
    assert!(
        leg.playback()
            .iter()
            .all(|p| p.response_id != "resp:speak-3")
    );
    assert!(host.push(method::OUTBOUND, &last, Some(84)));
    assert_eq!(
        recv_response(&host, 84, WAIT).unwrap()["external_message_id"],
        "resp:speak-3"
    );

    // Hanging up waits for the reply still playing, then says the last words.
    let hang_up = |id: &str, args: Value| {
        let end = action(&host, id, ActionName::VoiceEndCall, args);
        assert!(host.push(method::ACTION_REQUEST, &end, None));
        let grant = ActionAuthorize {
            meta: host.meta(),
            request_id: id.into(),
            decision: Decision::Granted,
            approval_digest: Some(end.digest()),
            expires_at: now_ms() + 60_000,
        };
        assert!(host.push(method::ACTION_AUTHORIZE, &grant, None));
    };
    let bye = json!({"call_id": "CA900", "last_words": "Goodbye.", "reason": "done"});
    let mark = |id: &str| json!({"event": "mark", "mark": {"name": id}});
    let saying = |text: &str| leg.playback().last().is_some_and(|p| p.text == text);
    let hung_up = || leg.events().iter().any(|e| e.starts_with("hangup:"));
    hang_up("end-1", bye.clone());
    std::thread::sleep(Duration::from_millis(100));
    assert!(saying("Anything else?") && !hung_up());
    media(&mark("resp:speak-3"));
    assert!(wait_until(WAIT, || saying("Goodbye.")));

    // The caller talks over them, so they may not be done: the line stays open, and the agent is
    // told so. While they go on, last words are refused rather than said over them.
    assert!(talks_over());
    let kept = action_result(&host);
    assert_eq!(kept["status"], "error");
    let why = kept["error"]["message"].as_str().unwrap();
    assert!(
        why.starts_with("The line is still open: they were talking"),
        "{why}"
    );
    let said = leg.playback().len();
    hang_up("end-2", bye.clone());
    assert_eq!(action_result(&host)["error"], kept["error"]);
    assert_eq!(leg.playback().len(), said);
    assert!(!hung_up() && handler.active_calls() == 1);

    // The model breaks off before the end of them, so they weren't heard.
    handle_realtime_event("CA900", &follow_up, handler, client, now_ms());
    hang_up("end-cut", bye.clone());
    assert!(wait_until(WAIT, || leg.playback().len() == said + 1));
    let cut = format!("cut:{}", leg.playback().last().unwrap().response_id);
    media(&mark(&cut));
    let why = action_result(&host)["error"]["message"].to_string();
    assert!(why.contains("the voice model broke off"), "{why}");

    // Saying nothing more still lets them interrupt what is playing.
    let more = outbound(&host, "CA900", "speak-more", "One more thing.");
    assert!(host.push(method::OUTBOUND, &more, Some(84)));
    recv_response(&host, 84, WAIT).unwrap();
    hang_up("end-quiet", json!({"call_id": "CA900"}));
    std::thread::sleep(Duration::from_millis(100));
    assert!(talks_over());
    assert_eq!(action_result(&host)["error"], kept["error"]);
    assert!(!hung_up());
    let said = leg.playback().len();

    // Heard in full, but the line doesn't drop: the call stays as it was, to try again.
    handle_realtime_event("CA900", &follow_up, handler, client, now_ms());
    leg.fail_next_hangup(RpcError::new(code::RETRYABLE, "Twilio is down"));
    hang_up("end-3", bye);
    assert!(wait_until(WAIT, || leg.playback().len() == said + 1));
    std::thread::sleep(Duration::from_millis(100));
    assert!(!hung_up(), "the last words are still playing");
    media(&mark(&leg.playback().last().unwrap().response_id));
    let failed = action_result(&host);
    let why = failed["error"]["message"].as_str().unwrap();
    assert_eq!(
        why,
        "The line may still be open: Twilio is down. They did hear your last words"
    );
    assert_eq!(handler.active_calls(), 1);

    hang_up("end-4", json!({"call_id": "CA900", "reason": "done"}));
    assert_eq!(action_result(&host)["result"]["ended"], true);
    let events = leg.events();
    assert_eq!(events.last().unwrap(), "hangup:CA900:done");
    assert_eq!(handler.active_calls(), 0);
    // A second hang-up, as after the caller's own, says the call is over.
    hang_up("end-5", json!({"call_id": "CA900"}));
    let over = action_result(&host);
    assert_eq!(over["error"]["data"]["reason"], "call_ended");

    // The last turn finishes after hangup.
    let late = outbound(&host, "CA900", "speak-4", "Goodbye.");
    assert!(host.push(method::OUTBOUND, &late, Some(85)));
    let ended = recv_response(&host, 85, WAIT).unwrap_err();
    assert_eq!(ended.code, code::TERMINAL);
    assert_eq!(ended.data.unwrap()["reason"], "call_ended");
    assert!(ended.message.contains("call ended"));
    // One that did play keeps its receipt, so `call_ended` always means never spoken.
    assert_eq!(recv_repeat(&host, &early, 91), first);
    assert_eq!(leg.events(), events);

    let unknown = outbound(&host, "never-registered", "other", "Hello?");
    assert!(host.push(method::OUTBOUND, &unknown, Some(86)));
    assert_eq!(recv_response(&host, 86, WAIT).unwrap_err().data, None);

    sense.stop();
}

/// A call `CA1` on a loopback leg, with nothing said on it yet.
fn quiet_call() -> (Arc<RecordingCallControl>, VoiceHandler) {
    let leg = Arc::new(RecordingCallControl::default());
    let handler = VoiceHandler::new(
        BASE_URL,
        ReconnectConfig::default(),
        Arc::clone(&leg) as Arc<dyn CallControlSink>,
        Arc::new(NullSink),
        Arc::new(ShutdownSignal::default()),
    );
    handler.register_call("CA1", TRANSPORT_PSTN, "+15550101", Some("MZ1"));
    (leg, handler)
}

#[test]
fn a_stopped_replys_mark_leaves_the_floor_with_the_caller() {
    let (host, _connector) = MockHost::new("tok-voice", Limits::default(), true);
    let (leg, handler) = quiet_call();
    let say = |key: &str| handler.outbound(outbound(&host, "CA1", key, "We open at nine."));
    assert!(say("speak-1").is_ok());
    assert!(handler.on_caller_speech("CA1", "item-1", None).is_some());
    // `clear` makes Twilio return the stopped reply's mark at once. They are still talking.
    handler.on_assistant_speech_done("CA1", "resp:speak-1");
    let held = say("speak-2").unwrap_err();
    assert!(
        held.message.contains("caller_has_floor"),
        "{}",
        held.message
    );
    assert_eq!(leg.playing("CA1"), []);
    handler.on_caller_transcript("CA1", "item-1");
    assert!(say("speak-2").is_ok());
}

#[test]
fn a_hang_up_waits_for_a_reply_that_got_in_first_and_stays_if_they_talk_over_it() {
    let (host, _connector) = MockHost::new("tok-voice", Limits::default(), true);
    for talks_over in [false, true] {
        let (leg, handler) = quiet_call();
        let (reached, go) = leg.hold_next_speech();
        let hung_up = || leg.events().iter().any(|e| e.starts_with("hangup:"));
        std::thread::scope(|scope| {
            scope.spawn(|| handler.outbound(outbound(&host, "CA1", "speak-1", "One moment.")));
            reached.recv_timeout(WAIT).unwrap();
            // Nothing is playing when the hang-up looks, so it waits only for its turn.
            handler.on_assistant_speech_done("CA1", "resp:speak-1");
            let args = json!({"call_id": "CA1"});
            let end = action(&host, "end-1", ActionName::VoiceEndCall, args);
            let end = scope.spawn(|| handler.execute_action(&{ end }));
            std::thread::sleep(Duration::from_millis(100));
            handler.on_assistant_speech_started("CA1", "resp:speak-2");
            let caller = talks_over.then(|| {
                let speaks = scope.spawn(|| handler.on_caller_speech("CA1", "item-1", None));
                std::thread::sleep(Duration::from_millis(100));
                speaks
            });
            go.send(()).unwrap();
            let early = wait_until(Duration::from_millis(100), hung_up);
            handler.on_assistant_speech_done("CA1", "resp:speak-2");
            assert!(!early, "it hung up over a reply or a caller");
            assert!(caller.is_none_or(|c| c.join().unwrap().is_some()));
            let end = end.join().unwrap();
            assert_eq!(end.status == ActionStatus::Ok, !talks_over);
        });
        assert_eq!(hung_up(), !talks_over);
    }
}

#[test]
fn a_hang_up_stays_if_they_speak_in_the_silence_after_the_last_words() {
    let (host, _connector) = MockHost::new("tok-voice", Limits::default(), true);
    let (leg, handler) = quiet_call();
    let (reached, go) = leg.hold_next_speech();
    let args = json!({"call_id": "CA1", "last_words": "Goodbye."});
    let end = action(&host, "end-1", ActionName::VoiceEndCall, args);
    let end = std::thread::scope(|scope| {
        let end = scope.spawn(|| handler.execute_action(&{ end }));
        let last_words = reached.recv_timeout(WAIT).unwrap();
        // They heard it all, then spoke before the hang-up looked again.
        handler.on_assistant_speech_done("CA1", &last_words);
        assert!(handler.on_caller_speech("CA1", "item-1", None).is_none());
        go.send(()).unwrap();
        end.join().unwrap()
    });
    assert_ne!(end.status, ActionStatus::Ok);
    assert!(!leg.events().iter().any(|e| e.starts_with("hangup:")));
}

#[test]
fn a_reply_on_its_way_to_the_model_still_stops() {
    let (host, _connector) = MockHost::new("tok-voice", Limits::default(), true);
    let speech = |h: &VoiceHandler| h.on_caller_speech("CA1", "item-1", None).is_some();
    let cancel = |h: &VoiceHandler| {
        let args = json!({"call_id": "CA1"});
        h.execute_action(&action(&host, "stop-1", ActionName::ResponseCancel, args))
            .status
            == ActionStatus::Ok
    };
    for stop in [&speech as &(dyn Fn(&VoiceHandler) -> bool + Sync), &cancel] {
        let (leg, handler) = quiet_call();
        let reply = outbound(&host, "CA1", "speak-1", "We open at nine.");
        let (reached, go) = leg.hold_next_speech();
        std::thread::scope(|scope| {
            let spoken = scope.spawn(|| handler.outbound(reply));
            reached.recv_timeout(WAIT).unwrap();
            let stopped = scope.spawn(|| stop(&handler));
            // Stopping it now would come too early to stop anything, so it waits its turn.
            wait_until(Duration::from_millis(100), || stopped.is_finished());
            go.send(()).unwrap();
            assert!(spoken.join().unwrap().is_ok());
            assert!(stopped.join().unwrap());
        });
        assert_eq!(leg.playing("CA1"), [], "{:?}", leg.events());
    }
}

#[test]
fn caller_audio_during_a_realtime_socket_drop_reaches_the_model_in_order_after_reconnect() {
    let leg = Arc::new(RecordingCallControl::default());
    let handler = VoiceHandler::new(
        "https://voice.example.test",
        ReconnectConfig::default(),
        Arc::clone(&leg) as Arc<dyn CallControlSink>,
        Arc::new(NullSink),
        Arc::new(ShutdownSignal::default()),
    );
    handler.register_call("CA-DROP", TRANSPORT_PSTN, "+15550101", Some("MZ-DROP"));

    let audio = voiced_frames(30, 2_000.0);
    for (i, frame) in audio.iter().enumerate() {
        let now = i as u64 * 20;
        if i == 10 {
            assert!(matches!(
                handler.on_realtime_socket_drop("CA-DROP", now),
                Some(LinkState::Reconnecting { attempt: 1, .. })
            ));
        }
        if i == 20 {
            assert_eq!(leg.caller_audio("CA-DROP").len(), 10);
            assert_eq!(handler.on_realtime_reconnected("CA-DROP"), 10);
        }
        handler.on_inbound_mulaw("CA-DROP", frame, 20, now);
    }

    let heard = leg.caller_audio("CA-DROP");
    assert_eq!(
        heard.iter().map(|c| c.seq).collect::<Vec<_>>(),
        (1..=30).collect::<Vec<u64>>()
    );
    assert_eq!(
        heard
            .iter()
            .flat_map(|c| c.bytes.clone())
            .collect::<Vec<u8>>(),
        audio.concat()
    );
}

#[test]
fn a_probe_says_whether_the_public_address_reaches_this_phone_line() {
    let audio_dir = tempfile::tempdir().unwrap();
    let start = |public: SocketAddr| {
        let (_host, connector) = MockHost::new("tok-voice", Limits::default(), true);
        VoiceSense::start(
            VoiceConfig {
                public_base_url: format!("http://{public}"),
                ..config(audio_dir.path())
            },
            "tok-voice",
            Arc::new(connector),
            Arc::new(RecordingCallControl::default()),
            Arc::new(MemorySink::default()) as Arc<dyn TelemetrySink>,
        )
        .unwrap()
    };
    // A tunnel to the first line, asked once by that line and once by another.
    let tunnel = TcpListener::bind("127.0.0.1:0").unwrap();
    let ours = tunnel.local_addr().unwrap();
    let reached = start(ours);
    let line = reached.local_addr().unwrap();
    let carried = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut asked, _) = tunnel.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                asked.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            let mut answer = TcpStream::connect(line).unwrap();
            answer.write_all(&request).unwrap();
            std::io::copy(&mut answer, &mut asked).unwrap();
        }
    });
    let says = reached.handler().probe().unwrap();
    assert_eq!(
        says,
        format!("calls get in: http://{ours} reaches this phone line")
    );

    let nobody = RefusingAddress::hold();
    let dead = nobody.addr();
    let unreached = start(dead);
    let listen = unreached.local_addr().unwrap();
    let why = unreached.handler().probe().unwrap_err().message;
    assert!(why.contains("this Mac gets no answer there"), "{why}");
    let fix = format!(
        " Fix: start the tunnel or proxy that brings every path of http://{dead} to {listen}; if the address changed, run `ouro connect voice --agent <agent> --public-url <the new one>`"
    );
    assert!(why.contains(&fix), "{why}");

    let elsewhere = start(ours);
    let why = elsewhere.handler().probe().unwrap_err().message;
    assert!(why.contains("another agent or another Mac"), "{why}");
    carried.join().unwrap();

    // Twilio's calls don't follow a redirect, so neither does the probe.
    let moved = TcpListener::bind("127.0.0.1:0").unwrap();
    let redirected = start(moved.local_addr().unwrap());
    let home = redirected.local_addr().unwrap();
    let answers = std::thread::spawn(move || {
        let (mut asked, _) = moved.accept().unwrap();
        let _ = asked.read(&mut [0; 1024]);
        let to = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{home}/health\r\nContent-Length: 0\r\n\r\n"
        );
        asked.write_all(to.as_bytes()).unwrap();
    });
    let why = redirected.handler().probe().unwrap_err().message;
    assert!(why.contains("answers HTTP 302"), "{why}");
    answers.join().unwrap();

    unreached
        .handler()
        .register_call("CA1", "twilio-media-stream", "+15550000003", None);
    let says = unreached.handler().probe().unwrap();
    assert!(says.contains("one is going on now"), "{says}");
    for sense in [reached, unreached, elsewhere, redirected] {
        sense.stop();
    }
}
