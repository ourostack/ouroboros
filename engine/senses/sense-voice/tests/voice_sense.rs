use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::{
    ActionAuthorize, ActionName, ActionRequest, Decision, Frame, Limits, NullSink, OutboundKind,
    OutboundParams, RpcError, method, now_ms,
};
use ouro_voice_sense::auth::{
    CallDirection, CallTokenClaims, CallTokenPurpose, PendingCallRecord, mint_call_token,
};
use ouro_voice_sense::media::{AudioArtifactClaims, mint_audio_token};
use ouro_voice_sense::reconnect::LinkState;
use sense_voice::sip::{RealtimeEventOutcome, compute_openai_webhook_sig, handle_realtime_event};
use sense_voice::twilio::{MediaFrameOutcome, compute_twilio_signature, handle_media_stream_frame};
use sense_voice::{CallControlSink, VoiceConfig, VoiceSense};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct RecordingControl {
    events: Mutex<Vec<String>>,
}

impl RecordingControl {
    fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn push(&self, entry: String) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(entry);
    }
}

impl CallControlSink for RecordingControl {
    fn speak(&self, call_id: &str, _response_id: &str, text: &str) -> Result<(), RpcError> {
        self.push(format!("speak:{call_id}:{text}"));
        Ok(())
    }
    fn cancel_response(&self, call_id: &str, frame: &Value) -> Result<(), RpcError> {
        self.push(format!("cancel:{call_id}:{}", frame["type"]));
        Ok(())
    }
    fn send_dtmf(&self, call_id: &str, digits: &str) -> Result<(), RpcError> {
        self.push(format!("dtmf:{call_id}:{digits}"));
        Ok(())
    }
    fn transfer_call(&self, call_id: &str, target: &str, warm: bool) -> Result<(), RpcError> {
        self.push(format!("pass:{call_id}:{target}:{warm}"));
        Ok(())
    }
    fn hangup(&self, call_id: &str, reason: &str) -> Result<(), RpcError> {
        self.push(format!("hangup:{call_id}:{reason}"));
        Ok(())
    }
}

#[test]
fn voice_sense_wires_host_actions_barge_in_sip_and_authenticated_audio_serving() {
    let audio_dir = tempfile::tempdir().unwrap();
    let call_dir = audio_dir.path().join("CA777");
    std::fs::create_dir_all(&call_dir).unwrap();
    std::fs::write(call_dir.join("clip.wav"), b"RIFFvoice").unwrap();
    let out_dir = audio_dir.path().join("outbound");
    std::fs::create_dir_all(&out_dir).unwrap();
    std::fs::write(out_dir.join("leak.json"), b"{\"secret\":1}").unwrap();

    let (host, connector) = MockHost::new("tok-voice", Limits::default(), true);
    let control = Arc::new(RecordingControl::default());
    let cfg = VoiceConfig::new(
        "assistant",
        "127.0.0.1:0",
        "https://voice.example.test",
        "twilio-secret-key",
        "openai-wh-secret",
        audio_dir.path().to_path_buf(),
    );
    let sense = VoiceSense::start(
        cfg.clone(),
        "tok-voice",
        Arc::new(connector),
        Arc::clone(&control) as Arc<dyn CallControlSink>,
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(Duration::from_secs(3)));
    let listen = sense.local_addr().unwrap();

    // 1. Authenticated /audio/ route serves valid audio, rejects unauth and .json files.
    let audio_tok = mint_audio_token(
        b"twilio-secret-key",
        &AudioArtifactClaims {
            call_id: "CA777".into(),
            file_name: "clip.wav".into(),
            expires_at_ms: now_ms() + 60_000,
        },
    )
    .unwrap();
    let ok_audio = ureq::get(&format!("http://{listen}/audio/CA777/clip.wav"))
        .set("Authorization", &format!("Bearer {audio_tok}"))
        .call()
        .unwrap();
    assert_eq!(ok_audio.status(), 200);
    assert_eq!(ok_audio.into_string().unwrap(), "RIFFvoice");

    let unauth_audio = ureq::get(&format!("http://{listen}/audio/CA777/clip.wav")).call();
    assert!(matches!(unauth_audio, Err(ureq::Error::Status(401, _))));
    let json_leak = ureq::get(&format!("http://{listen}/audio/outbound/leak.json"))
        .set("Authorization", &format!("Bearer {audio_tok}"))
        .call();
    assert!(matches!(json_leak, Err(ureq::Error::Status(403, _))));

    // 2. Twilio /incoming webhook verifies X-Twilio-Signature and mints single-use OuroToken.
    let mut form = BTreeMap::new();
    form.insert("CallSid".into(), "CA777".into());
    form.insert("From".into(), "+15550101".into());
    form.insert("To".into(), "+15550199".into());
    let sig = compute_twilio_signature(
        "twilio-secret-key",
        "https://voice.example.test/incoming",
        &form,
    );
    let encoded_form = "CallSid=CA777&From=%2B15550101&To=%2B15550199";
    let bad_tw = ureq::post(&format!("http://{listen}/incoming"))
        .set("X-Twilio-Signature", "forged")
        .send_string(encoded_form);
    assert!(matches!(bad_tw, Err(ureq::Error::Status(401, _))));

    // Unsigned /stream-ended must also return 401 (no live-call oracle).
    let bad_end = ureq::post(&format!("http://{listen}/stream-ended"))
        .set("X-Twilio-Signature", "forged")
        .send_string("CallSid=CA777&CallStatus=completed");
    assert!(matches!(bad_end, Err(ureq::Error::Status(401, _))));

    // SIP TwiML escapes `&` as `&amp;` so XML is always well-formed.
    let mut sip_cfg = cfg.clone();
    sip_cfg.sip_uri = Some("sip:agent@example.test?transport=tls".into());
    let sip_twiml = sense_voice::twilio::admit_incoming_call(
        &sip_cfg,
        sense.pending(),
        &form,
        "nonce-xml-test",
        now_ms(),
    );
    assert!(
        sip_twiml.contains("&amp;X-Ouro-Agent=") && sip_twiml.contains("&amp;X-Ouro-Call-Token="),
        "expected XML-escaped &amp; in Sip URI: {sip_twiml}"
    );

    let ok_tw = ureq::post(&format!("http://{listen}/incoming"))
        .set("X-Twilio-Signature", &sig)
        .send_string(encoded_form)
        .unwrap();
    let twiml = ok_tw.into_string().unwrap();
    assert!(twiml.contains("OuroToken"));
    let tok_start = twiml.find("value=\"").unwrap() + 7;
    let tok_end = twiml[tok_start..].find('"').unwrap() + tok_start;
    let ouro_tok = &twiml[tok_start..tok_end];

    // 3. Media Stream `start` consumes token once; replay fails closed.
    let mut active_call = None;
    let start_frame = json!({
        "event": "start",
        "start": {
            "callSid": "CA777",
            "streamSid": "MZ777",
            "customParameters": {"OuroToken": ouro_tok}
        }
    });
    assert!(matches!(
        handle_media_stream_frame(
            &start_frame,
            &cfg,
            sense.pending(),
            sense.handler(),
            Some(sense.client()),
            &mut active_call,
            now_ms(),
        ),
        MediaFrameOutcome::Admitted { .. }
    ));
    let mut replay_call = None;
    assert_eq!(
        handle_media_stream_frame(
            &start_frame,
            &cfg,
            sense.pending(),
            sense.handler(),
            Some(sense.client()),
            &mut replay_call,
            now_ms(),
        ),
        MediaFrameOutcome::Rejected("replayed_or_unknown_call")
    );

    // 4. Outbound speech -> sustained loud caller mu-law frames trigger barge-in response.cancel + host notification.
    let out = OutboundParams {
        meta: host.meta(),
        idempotency_key: "speak-1".into(),
        transport: "voice_pstn".into(),
        conversation_id: "CA777".into(),
        thread_id: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "Hello caller, how can I help?".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(host.push(method::OUTBOUND, &out, Some(70)));
    assert!(matches!(
        host.recv(Duration::from_secs(2)),
        Some(Frame::Response {
            id: 70,
            outcome: Ok(_)
        })
    ));

    // Loud mu-law byte 0x00 decodes to peak amplitude -> 9 * 20 ms = 180 ms crosses 160 ms threshold.
    let loud_b64 = STANDARD.encode([0x00u8; 160]);
    let mut barge_triggered = false;
    for i in 0..10 {
        let mf = json!({"event": "media", "media": {"payload": loud_b64}});
        if let MediaFrameOutcome::BargeIn(cancel) = handle_media_stream_frame(
            &mf,
            &cfg,
            sense.pending(),
            sense.handler(),
            Some(sense.client()),
            &mut active_call,
            now_ms() + i * 20,
        ) {
            assert_eq!(cancel.realtime_cancel_frame["type"], "response.cancel");
            barge_triggered = true;
            break;
        }
    }
    assert!(
        barge_triggered,
        "sustained caller speech must emit response.cancel"
    );
    let barge_frame = host
        .recv_method(method::BARGE_IN, Duration::from_secs(2))
        .expect("host should receive sense.barge_in");
    assert!(matches!(barge_frame, Frame::Notification { .. }));

    // 5. Typed host->plugin actions: DTMF, response.cancel, and authorized voice_pass + voice_end_call.
    let dtmf_req = ActionRequest {
        meta: host.meta(),
        request_id: "act-dtmf".into(),
        action: ActionName::VoiceSendDtmf,
        args: json!({"call_id": "CA777", "digits": "123#"}),
        deadline: now_ms() + 60_000,
    };
    assert!(host.push(method::ACTION_REQUEST, &dtmf_req, None));
    let dtmf_res = host
        .recv_method(method::ACTION_RESULT, Duration::from_secs(2))
        .unwrap();
    let Frame::Notification { params, .. } = dtmf_res else {
        panic!("expected action result");
    };
    assert_eq!(params["status"], "ok");

    // Consequential voice_pass requires host ActionAuthorize with matching digest.
    let pass_req = ActionRequest {
        meta: host.meta(),
        request_id: "act-pass".into(),
        action: ActionName::VoicePass,
        args: json!({"call_id": "CA777", "target": "+15550155", "warm_transfer": true}),
        deadline: now_ms() + 60_000,
    };
    let pass_digest = pass_req.digest();
    assert!(host.push(method::ACTION_REQUEST, &pass_req, None));
    let auth = ActionAuthorize {
        meta: host.meta(),
        request_id: "act-pass".into(),
        decision: Decision::Granted,
        approval_digest: Some(pass_digest),
        expires_at: now_ms() + 60_000,
    };
    assert!(host.push(method::ACTION_AUTHORIZE, &auth, None));
    let pass_res = host
        .recv_method(method::ACTION_RESULT, Duration::from_secs(2))
        .unwrap();
    let Frame::Notification { params, .. } = pass_res else {
        panic!("expected pass result");
    };
    assert_eq!(params["status"], "ok");

    // Socket-drop reconnect preserves active call state without dropping the call.
    assert!(matches!(
        sense.handler().on_realtime_socket_drop("CA777", now_ms()),
        Some(LinkState::Reconnecting { attempt: 1, .. })
    ));
    let _ = sense
        .handler()
        .on_realtime_reconnected("CA777", now_ms() + 250);

    // Transcription failure recovers cleanly via spoken prompt.
    let tx_fail = json!({"type": "conversation.item.input_audio_transcription.failed"});
    assert!(matches!(
        handle_realtime_event(
            "CA777",
            &tx_fail,
            sense.handler(),
            Some(sense.client()),
            now_ms()
        ),
        RealtimeEventOutcome::TranscriptionRecovered(_)
    ));

    // Authorized voice_end_call terminates immediately with post-call summary.
    let end_req = ActionRequest {
        meta: host.meta(),
        request_id: "act-end".into(),
        action: ActionName::VoiceEndCall,
        args: json!({"call_id": "CA777", "reason": "done"}),
        deadline: now_ms() + 60_000,
    };
    let end_digest = end_req.digest();
    assert!(host.push(method::ACTION_REQUEST, &end_req, None));
    assert!(host.push(
        method::ACTION_AUTHORIZE,
        &ActionAuthorize {
            meta: host.meta(),
            request_id: "act-end".into(),
            decision: Decision::Granted,
            approval_digest: Some(end_digest),
            expires_at: now_ms() + 60_000,
        },
        None,
    ));
    let end_res = host
        .recv_method(method::ACTION_RESULT, Duration::from_secs(2))
        .unwrap();
    let Frame::Notification { params, .. } = end_res else {
        panic!("expected end result");
    };
    assert_eq!(params["status"], "ok");
    assert_eq!(sense.handler().take_summaries().len(), 1);

    let events = control.events();
    assert!(events.iter().any(|e| e.starts_with("cancel:CA777:")));
    assert!(events.iter().any(|e| e == "dtmf:CA777:123#"));
    assert!(events.iter().any(|e| e == "pass:CA777:+15550155:true"));
    assert!(events.iter().any(|e| e == "hangup:CA777:done"));

    // 6. OpenAI SIP webhook signature + single-use X-Ouro-Call-Token admission.
    let sip_now = now_ms();
    let sip_tok = mint_call_token(
        b"twilio-secret-key",
        &CallTokenClaims {
            purpose: CallTokenPurpose::Sip,
            agent_id: "assistant".into(),
            call_id: "SIP-1".into(),
            direction: CallDirection::Inbound,
            expires_at_ms: sip_now + 60_000,
            nonce: "sip-n1".into(),
        },
    )
    .unwrap();
    sense
        .pending()
        .record(PendingCallRecord {
            call_id: "SIP-1".into(),
            agent_id: "assistant".into(),
            caller_external_id: "+15550202".into(),
            dialed_line: "+15550199".into(),
            direction: CallDirection::Inbound,
            nonce: "sip-n1".into(),
            expires_at_ms: sip_now + 60_000,
        })
        .unwrap();
    let sip_body = json!({
        "type": "realtime.call.incoming",
        "data": {
            "call_id": "SIP-1",
            "sip_headers": [
                {"name": "X-Ouro-Agent", "value": "assistant"},
                {"name": "X-Ouro-Call-Token", "value": sip_tok}
            ]
        }
    })
    .to_string();
    let ts_str = (sip_now / 1000).to_string();
    let sip_sig =
        compute_openai_webhook_sig(b"openai-wh-secret", "wh-1", &ts_str, sip_body.as_bytes());
    let sip_ok = ureq::post(&format!("http://{listen}/sip/openai"))
        .set("webhook-id", "wh-1")
        .set("webhook-timestamp", &ts_str)
        .set("webhook-signature", &sip_sig)
        .send_string(&sip_body)
        .unwrap();
    assert_eq!(sip_ok.status(), 200);
    assert_eq!(
        sense.handler().caller_external_id("SIP-1").as_deref(),
        Some("+15550202")
    );

    // OpenAI SIP webhook without X-Ouro-Call-Token fails closed with 403.
    let bad_sip_body = json!({
        "type": "realtime.call.incoming",
        "data": {
            "call_id": "SIP-UNAUTH",
            "sip_headers": [{"name": "X-Ouro-Agent", "value": "assistant"}]
        }
    })
    .to_string();
    let bad_sip_sig = compute_openai_webhook_sig(
        b"openai-wh-secret",
        "wh-2",
        &ts_str,
        bad_sip_body.as_bytes(),
    );
    let bad_sip = ureq::post(&format!("http://{listen}/sip/openai"))
        .set("webhook-id", "wh-2")
        .set("webhook-timestamp", &ts_str)
        .set("webhook-signature", &bad_sip_sig)
        .send_string(&bad_sip_body);
    assert!(matches!(bad_sip, Err(ureq::Error::Status(403, _))));

    // Tampered authorization digest on consequential voice_pass is refused cleanly.
    let tampered_req = ActionRequest {
        meta: host.meta(),
        request_id: "act-pass-bad".into(),
        action: ActionName::VoicePass,
        args: json!({"call_id": "SIP-1", "target": "+15550155"}),
        deadline: now_ms() + 60_000,
    };
    assert!(host.push(method::ACTION_REQUEST, &tampered_req, None));
    assert!(host.push(
        method::ACTION_AUTHORIZE,
        &ActionAuthorize {
            meta: host.meta(),
            request_id: "act-pass-bad".into(),
            decision: Decision::Granted,
            approval_digest: Some("tampered-wrong-digest".into()),
            expires_at: now_ms() + 60_000,
        },
        None,
    ));
    let denied = host
        .recv_method(method::ACTION_RESULT, Duration::from_secs(2))
        .unwrap();
    let Frame::Notification { params, .. } = denied else {
        panic!("expected refusal result");
    };
    assert_eq!(params["status"], "error");

    sense.stop();
}
