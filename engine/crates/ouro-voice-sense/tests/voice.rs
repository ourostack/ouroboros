use ouro_sense_sdk::{ActionName, ActionRequest, HostMeta};
use ouro_voice_sense::auth::{
    CallAuthError, CallDirection, CallTokenClaims, CallTokenPurpose, PendingCallRecord,
    PendingCallRegistry, is_safe_voice_id, mint_call_token, verify_call_token,
};
use ouro_voice_sense::control::{
    VoiceControlCommand, decode_control_request, validate_dtmf_digits, validate_e164,
};
use ouro_voice_sense::floor::{GateAction, VoiceFloorController, VoiceFloorOwner, VoiceFloorPhase};
use ouro_voice_sense::media::{AudioArtifactClaims, MediaError, handle_audio, mint_audio_token};
use ouro_voice_sense::reconnect::{LinkState, RealtimeSessionManager, ReconnectConfig};
use ouro_voice_sense::trust::{PSTN_CALLER_ID_MAX_TRUST, VoiceTrustLevel};
use serde_json::{Value, json};

#[test]
fn caller_speech_over_a_reply_dispatches_response_cancel() {
    let mut ctrl = VoiceFloorController::new("CA123", "voice_pstn");
    ctrl.set_stream_sid("MZ999");
    ctrl.on_call_connected();
    assert!(ctrl.gate_response_create("resp-1").allowed);
    assert!(ctrl.on_assistant_speech_started("resp-1").allowed);

    let cancel = ctrl
        .on_caller_speech_started("item-1")
        .expect("caller speech must trigger barge-in cancel");
    assert_eq!(cancel.call_id, "CA123");
    assert_eq!(cancel.response_id.as_deref(), Some("resp-1"));
    assert_eq!(cancel.realtime_cancel_frame["type"], "response.cancel");
    assert_eq!(cancel.realtime_cancel_frame["response_id"], "resp-1");
    assert_eq!(
        cancel.twilio_clear_frame.as_ref().unwrap()["event"],
        "clear"
    );
    assert_eq!(
        cancel.twilio_clear_frame.as_ref().unwrap()["streamSid"],
        "MZ999"
    );
    assert_eq!(cancel.host_event.call_id, "CA123");
    assert_eq!(ctrl.phase(), VoiceFloorPhase::Interrupted);
    assert_eq!(ctrl.owner(), VoiceFloorOwner::Caller);
    assert_eq!(ctrl.speech_starts(), 1);
}

#[test]
fn floor_gate_blocks_post_hangup_speech() {
    let mut ctrl = VoiceFloorController::new("CA456", "voice_sip");
    ctrl.on_call_connected();

    // A reply held while the caller speaks is refused for good once the call hangs up.
    ctrl.on_caller_speech_started("item-1");
    assert_eq!(
        ctrl.gate_response_create("resp-delayed").action,
        GateAction::Delay
    );
    ctrl.request_hangup();
    assert!(ctrl.is_terminal());
    assert_eq!(
        ctrl.gate_response_create("resp-after-hangup").action,
        GateAction::Suppress
    );
}

#[test]
fn a_failed_transcript_frees_the_floor_without_ending_the_call() {
    let mut ctrl = VoiceFloorController::new("CA789", "voice_pstn");
    ctrl.on_call_connected();
    ctrl.on_caller_speech_started("item-1");
    for _ in 0..4 {
        ctrl.on_caller_transcript_final("item-1");
        assert!(!ctrl.is_terminal());
        assert_eq!(ctrl.phase(), VoiceFloorPhase::Listening);
    }
}

#[test]
fn socket_drop_buffers_audio_and_reconnects_cleanly() {
    let cfg = ReconnectConfig {
        base_backoff_ms: 100,
        max_backoff_ms: 800,
        max_attempts: 3,
        buffer_max_chunks: 3,
        buffer_max_bytes: 1024,
    };
    let mut mgr = RealtimeSessionManager::new(cfg);
    assert_eq!(mgr.state(), LinkState::Connected);

    // A dropped socket moves to Reconnecting with backoff; it does NOT kill the call.
    assert_eq!(mgr.on_socket_drop(11_600), Some((1, 11_700)));
    assert!(matches!(
        mgr.state(),
        LinkState::Reconnecting { attempt: 1, .. }
    ));

    // Audio arriving during the drop is buffered cleanly with bounded eviction.
    for i in 0..4u8 {
        assert!(
            mgr.on_inbound_audio(vec![i; 16], 20, 11_620 + u64::from(i))
                .is_none()
        );
    }
    assert_eq!(mgr.dropped_chunks(), 1);

    // Replacement socket connects -> replays buffered audio in arrival order.
    let replayed = mgr.on_reconnected();
    assert_eq!(replayed.len(), 3);
    assert_eq!(replayed[0].bytes, vec![1u8; 16]);
    assert_eq!(replayed[2].bytes, vec![3u8; 16]);
    assert_eq!(mgr.state(), LinkState::Connected);
    assert_eq!(mgr.reconnect_count(), 1);
}

#[test]
fn pstn_caller_id_trust_ceiling_never_elevates_to_friend_or_family() {
    assert_eq!(PSTN_CALLER_ID_MAX_TRUST, VoiceTrustLevel::Acquaintance);
    assert!(PSTN_CALLER_ID_MAX_TRUST < VoiceTrustLevel::Friend);
    assert_eq!(json!(PSTN_CALLER_ID_MAX_TRUST), "acquaintance");
}

#[test]
fn handle_audio_enforces_path_confinement_extension_allowlist_and_token_auth() {
    let dir = tempfile::tempdir().unwrap();
    let call_dir = dir.path().join("CA111");
    std::fs::create_dir_all(&call_dir).unwrap();
    std::fs::write(call_dir.join("greeting.wav"), b"RIFFaudio").unwrap();

    // Non-audio metadata file (the exact V-17 outbound/<id>.json exposure).
    let outbound_dir = dir.path().join("outbound");
    std::fs::create_dir_all(&outbound_dir).unwrap();
    std::fs::write(outbound_dir.join("job1.json"), b"{\"secret\":true}").unwrap();

    // File outside root for traversal test.
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("leak.wav"), b"SECRET").unwrap();

    let secret = b"super-secret-signing-key";
    let token = mint_audio_token(
        secret,
        &AudioArtifactClaims {
            call_id: "CA111".into(),
            file_name: "greeting.wav".into(),
            expires_at_ms: 5_000,
        },
    )
    .unwrap();

    // Valid token + valid audio file succeeds.
    let served = handle_audio(
        dir.path(),
        "CA111",
        "greeting.wav",
        &token,
        secret,
        1_000,
        1024,
    )
    .expect("authorized audio artifact should serve");
    assert_eq!(served.bytes, b"RIFFaudio");
    assert_eq!(served.content_type, "audio/wav");

    // Missing/bad/expired tokens rejected.
    assert_eq!(
        handle_audio(
            dir.path(),
            "CA111",
            "greeting.wav",
            "bad.tok",
            secret,
            1_000,
            1024
        ),
        Err(MediaError::Unauthorized)
    );
    assert_eq!(
        handle_audio(
            dir.path(),
            "CA111",
            "greeting.wav",
            &token,
            secret,
            6_000,
            1024
        ),
        Err(MediaError::Unauthorized)
    );

    // Non-audio extension (.json) rejected before touching disk.
    assert_eq!(
        handle_audio(
            dir.path(),
            "outbound",
            "job1.json",
            &token,
            secret,
            1_000,
            1024
        ),
        Err(MediaError::ForbiddenExtension)
    );

    // Traversal segments rejected.
    for (c, f) in [
        ("..", "greeting.wav"),
        ("CA111", "../leak.wav"),
        ("CA111/..", "greeting.wav"),
        ("CA111", "..\\leak.wav"),
    ] {
        assert_eq!(
            handle_audio(dir.path(), c, f, &token, secret, 1_000, 1024),
            Err(MediaError::PathTraversal)
        );
    }

    // Unix symlink escaping call directory rejected.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path().join("leak.wav"), call_dir.join("escape.wav"))
            .unwrap();
        let esc_tok = mint_audio_token(
            secret,
            &AudioArtifactClaims {
                call_id: "CA111".into(),
                file_name: "escape.wav".into(),
                expires_at_ms: 5_000,
            },
        )
        .unwrap();
        assert_eq!(
            handle_audio(
                dir.path(),
                "CA111",
                "escape.wav",
                &esc_tok,
                secret,
                1_000,
                1024
            ),
            Err(MediaError::PathTraversal)
        );
    }
}

#[test]
fn single_use_call_tokens_and_control_actions() {
    assert!(is_safe_voice_id("CA_123-abc.1"));
    assert!(!is_safe_voice_id(".."));
    assert!(!is_safe_voice_id("a/b"));

    let secret = b"twilio-auth-secret";
    let claims = CallTokenClaims {
        purpose: CallTokenPurpose::Stream,
        agent_id: "assistant".into(),
        call_id: "CA999".into(),
        direction: CallDirection::Inbound,
        expires_at_ms: 10_000,
        nonce: "nonce-1".into(),
    };
    let tok = mint_call_token(secret, &claims).unwrap();
    let parsed = verify_call_token(
        secret,
        &tok,
        CallTokenPurpose::Stream,
        "assistant",
        "CA999",
        5_000,
    )
    .unwrap();
    assert_eq!(parsed.nonce, "nonce-1");

    let reg = PendingCallRegistry::new(4);
    reg.record(PendingCallRecord {
        call_id: "CA999".into(),
        agent_id: "assistant".into(),
        caller_external_id: "+15550100".into(),
        dialed_line: "+15550199".into(),
        direction: CallDirection::Inbound,
        nonce: "nonce-1".into(),
        expires_at_ms: 10_000,
    })
    .unwrap();
    assert!(reg.consume("CA999", "nonce-1", 5_000).is_ok());
    // Single-use: replay fails closed.
    assert_eq!(
        reg.consume("CA999", "nonce-1", 5_000),
        Err(CallAuthError::UnknownOrReplayed)
    );

    // Control actions decode & validate DTMF.
    assert!(validate_dtmf_digits("123*#w").is_ok());
    assert!(validate_dtmf_digits("123;DROP").is_err());

    let req = ActionRequest {
        meta: HostMeta {
            nonce: "n".into(),
            seq: 1,
        },
        request_id: "r1".into(),
        action: ActionName::VoicePass,
        args: json!({"call_id": "CA999", "target": "+15550111", "warm_transfer": true}),
        deadline: 99_999,
    };
    assert_eq!(
        decode_control_request(&req).unwrap(),
        VoiceControlCommand::VoicePass {
            call_id: "CA999".into(),
            target: "+15550111".into(),
            reason: None,
            warm_transfer: true,
        }
    );

    // Placing a call takes an E.164 number, and why and a retry key when given.
    let place = ActionRequest {
        action: ActionName::VoicePlaceCall,
        args: json!({"to": " +15550143 ", "purpose": "  ", "opening": " Hi, it's me. ", "key": "k"}),
        ..req.clone()
    };
    assert_eq!(
        decode_control_request(&place).unwrap(),
        VoiceControlCommand::VoicePlaceCall {
            to: "+15550143".into(),
            purpose: None,
            opening: Some("Hi, it's me.".into()),
            key: Some("k".into()),
            follow: false,
            shared: false,
        }
    );
    // Following one takes the call, and an answer that names its question.
    let follow = |args: Value| {
        decode_control_request(&ActionRequest {
            action: ActionName::VoiceFollow,
            args,
            ..req.clone()
        })
    };
    let waits = |answer| VoiceControlCommand::VoiceFollow {
        call: ouro_voice_sense::control::Followed::Call("CA1".into()),
        answer,
    };
    assert_eq!(follow(json!({"call_id": "CA1"})).unwrap(), waits(None));
    assert_eq!(
        follow(json!({"call_id": "CA1", "answer": {"id": "q1", "text": " Yes. "}})).unwrap(),
        waits(Some(ouro_voice_sense::control::VoiceAnswer {
            to: ouro_voice_sense::control::AnswerTo::Question("q1".into()),
            once: None,
            text: "Yes.".into(),
        }))
    );
    assert_eq!(
        follow(json!({"call_id": "CA1", "answer": {"text": "Yes.", "once": "a"}})).unwrap(),
        waits(Some(ouro_voice_sense::control::VoiceAnswer {
            to: ouro_voice_sense::control::AnswerTo::Open,
            once: Some("a".into()),
            text: "Yes.".into(),
        })),
    );
    assert_eq!(
        follow(json!({"key": "placed"})).unwrap(),
        VoiceControlCommand::VoiceFollow {
            call: ouro_voice_sense::control::Followed::Key("placed".into()),
            answer: None,
        }
    );
    assert!(follow(json!({})).is_err());
    for bad in [
        "15550142",
        "+0155501",
        "+1555",
        "+1555014299999999",
        "+1555-0142",
    ] {
        assert!(validate_e164(bad).is_err(), "{bad}");
    }
    let missing = ActionRequest {
        args: json!({}),
        ..place
    };
    assert!(
        decode_control_request(&missing)
            .unwrap_err()
            .message
            .contains("`to`")
    );
}

#[test]
fn voice_edge_cases_exhaustion_and_queued_flush() {
    use ouro_voice_sense::reconnect::AudioRingBuffer;

    // Oversized audio chunk is dropped cleanly instead of panicking or overflowing cap.
    let mut ring = AudioRingBuffer::new(4, 16);
    ring.push(ouro_voice_sense::reconnect::AudioChunk {
        seq: 1,
        timestamp_ms: 1,
        duration_ms: 20,
        bytes: vec![0u8; 64],
    });
    assert!(ring.is_empty());
    assert_eq!(ring.dropped_chunks(), 1);

    // Exhausting max_attempts transitions to Exhausted.
    let cfg = ReconnectConfig {
        max_attempts: 1,
        base_backoff_ms: 50,
        ..ReconnectConfig::default()
    };
    let mut mgr = RealtimeSessionManager::new(cfg);
    assert!(mgr.on_socket_drop(100).is_some());
    assert!(mgr.on_socket_drop(150).is_none());
    assert_eq!(mgr.state(), LinkState::Exhausted);

    // A held reply is allowed as soon as the caller finishes their turn.
    let mut ctrl = VoiceFloorController::new("CA-Q", "voice_pstn");
    ctrl.on_call_connected();
    ctrl.on_caller_speech_started("item-1");
    assert_eq!(
        ctrl.gate_response_create("r-held").action,
        GateAction::Delay
    );
    ctrl.on_caller_transcript_final("item-1");
    assert!(ctrl.gate_response_create("r-held").allowed);
}

#[test]
fn mulaw_encoding_inverts_decoding_and_dtmf_plays_as_keypad_tones() {
    use ouro_voice_sense::control::{MULAW_SILENCE, dtmf_frequencies, dtmf_mulaw};
    use ouro_voice_sense::floor::{mulaw_to_pcm16, pcm16_to_mulaw};

    // ITU-T G.711's loudest samples and its silence.
    assert_eq!([0x00, 0x80, 0xff].map(mulaw_to_pcm16), [-32_124, 32_124, 0]);
    let is_tone = |audio: &[u8]| audio.iter().filter(|&&b| b == MULAW_SILENCE).count() < 80;

    // Every mu-law byte survives a round trip (0x7f is the second encoding of zero).
    for byte in 0..=255u8 {
        let expected = if byte == 0x7f { 0xff } else { byte };
        assert_eq!(
            pcm16_to_mulaw(mulaw_to_pcm16(byte)),
            expected,
            "{byte:#04x}"
        );
    }
    assert_eq!(pcm16_to_mulaw(i16::MIN), pcm16_to_mulaw(-32_635));

    // Keys map to their row and column tones; anything else is a pause.
    assert_eq!(dtmf_frequencies('5'), Some((770.0, 1336.0)));
    assert_eq!(dtmf_frequencies('d'), Some((941.0, 1633.0)));
    assert_eq!(dtmf_frequencies('*'), Some((941.0, 1209.0)));
    assert_eq!(dtmf_frequencies('w'), None);

    // Each key is 100 ms of tone then 60 ms of silence; `w` waits 500 ms.
    let audio = dtmf_mulaw("1w#");
    assert_eq!(audio.len(), 2 * (800 + 480) + 4_000);
    assert!(is_tone(&audio[..800]));
    assert!(audio[800..1_280].iter().all(|&b| b == MULAW_SILENCE));
    assert!(audio[1_280..5_280].iter().all(|&b| b == MULAW_SILENCE));
    assert!(is_tone(&audio[5_280..6_080]));
}
