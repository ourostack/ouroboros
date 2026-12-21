use ouro_sense_sdk::{ActionName, ActionRequest, HostMeta};
use ouro_voice_sense::auth::{
    CallAuthError, CallDirection, CallTokenClaims, CallTokenPurpose, PendingCallRecord,
    PendingCallRegistry, is_safe_voice_id, mint_call_token, verify_call_token,
};
use ouro_voice_sense::control::{
    VoiceControlCommand, decode_control_request, validate_dtmf_digits, validate_e164,
};
use ouro_voice_sense::floor::{
    BargeInConfig, GateAction, TranscriptionFailureOutcome, VoiceFloorController, VoiceFloorOwner,
    VoiceFloorPhase,
};
use ouro_voice_sense::media::{AudioArtifactClaims, MediaError, handle_audio, mint_audio_token};
use ouro_voice_sense::reconnect::{LinkState, RealtimeSessionManager, ReconnectConfig};
use ouro_voice_sense::summary::{SpeakerRole, TranscriptRecorder};
use ouro_voice_sense::trust::{PSTN_CALLER_ID_MAX_TRUST, VoiceTrustLevel};
use serde_json::json;

#[test]
fn weak_noise_does_not_cancel_reply_but_real_speech_dispatches_response_cancel() {
    let mut ctrl = VoiceFloorController::new("CA123", "voice_pstn", BargeInConfig::default());
    ctrl.set_stream_sid("MZ999");
    ctrl.on_call_connected();
    assert!(ctrl.gate_response_create("resp-1").allowed);
    assert!(ctrl.on_assistant_speech_started("resp-1").allowed);

    // Weak room noise / transient click below 0.06 RMS or shorter than 160 ms never cancels.
    assert!(ctrl.on_caller_audio_energy(0.02, 40).is_none());
    assert!(ctrl.on_caller_audio_energy(0.05, 200).is_none());
    assert!(ctrl.on_caller_audio_energy(0.25, 60).is_none());
    assert_eq!(ctrl.phase(), VoiceFloorPhase::Speaking);
    assert_eq!(ctrl.active_response_id(), Some("resp-1"));

    // Silence resets incomplete speech burst.
    assert!(ctrl.on_caller_audio_energy(0.005, 150).is_none());

    // Genuine sustained speech crosses 160 ms threshold -> emits response.cancel + Twilio clear.
    assert!(ctrl.on_caller_audio_energy(0.18, 80).is_none());
    let cancel = ctrl
        .on_caller_audio_energy(0.22, 100)
        .expect("calibrated caller speech must trigger barge-in cancel");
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
    assert_eq!(ctrl.barge_in_count(), 1);
}

#[test]
fn floor_gate_blocks_post_hangup_speech() {
    let mut ctrl = VoiceFloorController::new("CA456", "voice_sip", BargeInConfig::default());
    ctrl.on_call_connected();

    // Queue a response while caller speaks, then hangup immediately: queued response MUST be suppressed.
    ctrl.on_calibrated_caller_speech(0.25);
    assert_eq!(
        ctrl.gate_response_create("resp-delayed").action,
        GateAction::Delay
    );
    let teardown = ctrl.request_hangup("caller_said_bye");
    assert_eq!(teardown.call_id, "CA456");
    assert!(ctrl.is_terminal());
    assert_eq!(
        ctrl.gate_response_create("resp-after-hangup").action,
        GateAction::Suppress
    );
    assert!(ctrl.flush_queued_response().is_none());
}

#[test]
fn transcription_failed_recovers_without_killing_call() {
    let mut ctrl = VoiceFloorController::new("CA789", "voice_pstn", BargeInConfig::default());
    ctrl.on_call_connected();

    match ctrl.on_transcription_failed() {
        TranscriptionFailureOutcome::Recover {
            consecutive_failures,
            recovery_prompt,
        } => {
            assert_eq!(consecutive_failures, 1);
            assert!(!recovery_prompt.is_empty());
        }
        other => panic!("expected recovery, got {other:?}"),
    }
    assert!(!ctrl.is_terminal());
    assert_eq!(ctrl.phase(), VoiceFloorPhase::Listening);

    let _ = ctrl.on_transcription_failed();
    match ctrl.on_transcription_failed() {
        TranscriptionFailureOutcome::Recover {
            consecutive_failures,
            recovery_prompt,
        } => {
            assert_eq!(consecutive_failures, 3);
            assert!(recovery_prompt.contains("transfer"));
        }
        other => panic!("expected escalated recovery, got {other:?}"),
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
fn single_use_call_tokens_and_control_actions_and_summaries() {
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
        args: json!({"to": " +442071838750 ", "purpose": "  ", "key": "k"}),
        ..req.clone()
    };
    assert_eq!(
        decode_control_request(&place).unwrap(),
        VoiceControlCommand::VoicePlaceCall {
            to: "+442071838750".into(),
            purpose: None,
            key: Some("k".into()),
        }
    );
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

    // Post-call summary builds structured Markdown for desk/_record and arc.
    let mut rec = TranscriptRecorder::new("CA999", "voice_pstn", "+15550100", 1_000);
    rec.record(
        SpeakerRole::Caller,
        "Hi, checking on Tuesday.",
        1_500,
        false,
    );
    rec.record(
        SpeakerRole::Assistant,
        "Tuesday at 2 PM is open.",
        2_100,
        false,
    );
    let summary = rec.finalize(4_000, "caller_hangup");
    assert_eq!(summary.duration_ms, 3_000);
    assert_eq!(summary.utterance_count, 2);
    assert!(summary.markdown.contains("Tuesday at 2 PM is open."));
}

#[test]
fn voice_edge_cases_energy_exhaustion_and_queued_flush() {
    use ouro_voice_sense::floor::{mulaw_rms_energy, pcm16_rms_energy};
    use ouro_voice_sense::reconnect::AudioRingBuffer;

    // Quiet mu-law silence (0xFF) has near-zero RMS; full-scale PCM16 has ~1.0 RMS.
    assert!(mulaw_rms_energy(&[0xff; 160]) < 0.01);
    assert!(pcm16_rms_energy(&[i16::MAX; 160]) > 0.9);
    assert_eq!(mulaw_rms_energy(&[]), 0.0);
    assert_eq!(pcm16_rms_energy(&[]), 0.0);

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

    // Delayed response flushes cleanly once caller finishes their turn.
    let mut ctrl = VoiceFloorController::new("CA-Q", "voice_pstn", BargeInConfig::default());
    ctrl.on_call_connected();
    ctrl.on_calibrated_caller_speech(0.3);
    assert_eq!(
        ctrl.gate_response_create("r-queued").action,
        GateAction::Delay
    );
    ctrl.on_caller_transcript_final();
    let (rid, dec) = ctrl
        .flush_queued_response()
        .expect("queued response should flush");
    assert_eq!(rid, "r-queued");
    assert!(dec.allowed);
}

#[test]
fn mulaw_encoding_inverts_decoding_and_dtmf_plays_as_keypad_tones() {
    use ouro_voice_sense::control::{MULAW_SILENCE, dtmf_frequencies, dtmf_mulaw};
    use ouro_voice_sense::floor::{mulaw_rms_energy, mulaw_to_pcm16, pcm16_to_mulaw};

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
    assert!(mulaw_rms_energy(&audio[..800]) > 0.2);
    assert!(audio[800..1_280].iter().all(|&b| b == MULAW_SILENCE));
    assert!(audio[1_280..5_280].iter().all(|&b| b == MULAW_SILENCE));
    assert!(mulaw_rms_energy(&audio[5_280..6_080]) > 0.2);
}
