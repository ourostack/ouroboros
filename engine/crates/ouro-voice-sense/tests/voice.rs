use ouro_sense_sdk::{ActionName, ActionRequest, HostMeta};
use ouro_voice_sense::auth::{
    CallAuthError, CallDirection, CallTokenClaims, CallTokenPurpose, PendingCallRecord,
    PendingCallRegistry, is_safe_voice_id, mint_call_token, verify_call_token,
};
use ouro_voice_sense::control::{
    VoiceControlCommand, decode_control_request, validate_dtmf_digits,
};
use ouro_voice_sense::floor::{
    BargeInConfig, GateAction, TranscriptionFailureOutcome, VoiceFloorController, VoiceFloorOwner,
    VoiceFloorPhase,
};
use ouro_voice_sense::media::{
    AudioArtifactClaims, MediaError, UrlAudioPolicy, handle_audio, is_forbidden_ip,
    mint_audio_token, read_url_audio, validate_audio_url,
};
use ouro_voice_sense::reconnect::{
    KeepaliveAction, LinkState, RealtimeSessionManager, ReconnectConfig,
};
use ouro_voice_sense::summary::{SpeakerRole, TranscriptRecorder};
use ouro_voice_sense::trust::{
    PSTN_CALLER_ID_MAX_TRUST, READ_ONLY_TOOLS, ToolGateVerdict, VoiceTransportKind,
    VoiceTrustLevel, effective_pstn_trust, enforce_voice_tool_gate, filter_advertised_voice_tools,
    validate_disclosure_instructions,
};
use serde_json::json;
use std::net::IpAddr;
use std::time::Duration;

#[test]
fn weak_noise_does_not_cancel_reply_but_real_speech_dispatches_response_cancel() {
    let mut ctrl = VoiceFloorController::new("CA123", "voice_pstn", BargeInConfig::default());
    ctrl.set_stream_sid("MZ999");
    ctrl.on_call_connected();
    assert!(ctrl.gate_response_create("resp-1").allowed);
    assert!(ctrl.on_assistant_speech_started("resp-1").allowed);

    // Weak room noise / transient click below 0.06 RMS or shorter than 160 ms never cancels.
    assert!(ctrl.on_caller_audio_energy(0.02, 40, "turn-1").is_none());
    assert!(ctrl.on_caller_audio_energy(0.05, 200, "turn-1").is_none());
    assert!(ctrl.on_caller_audio_energy(0.25, 60, "turn-1").is_none());
    assert_eq!(ctrl.phase(), VoiceFloorPhase::Speaking);
    assert_eq!(ctrl.active_response_id(), Some("resp-1"));

    // Silence resets incomplete speech burst.
    assert!(ctrl.on_caller_audio_energy(0.005, 150, "turn-1").is_none());

    // Genuine sustained speech crosses 160 ms threshold -> emits response.cancel + Twilio clear.
    assert!(ctrl.on_caller_audio_energy(0.18, 80, "turn-2").is_none());
    let cancel = ctrl
        .on_caller_audio_energy(0.22, 100, "turn-2")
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
fn floor_gate_blocks_post_hangup_and_stale_tool_speech() {
    let mut ctrl = VoiceFloorController::new("CA456", "voice_sip", BargeInConfig::default());
    ctrl.on_call_connected();

    ctrl.on_tool_started("tc-1", "lookup", Some("turn-1"), 1000);
    // Holding phrase over 6 words is rejected; short holding phrase allowed.
    assert!(
        !ctrl
            .can_speak_tool_holding("tc-1", "one two three four five six seven")
            .allowed
    );
    assert!(
        ctrl.can_speak_tool_holding("tc-1", "Checking that now.")
            .allowed
    );
    // Result cannot be spoken while tool is still running.
    assert_eq!(ctrl.can_speak_tool_result("tc-1").action, GateAction::Delay);

    // Caller interrupts with a newer turn -> older tool becomes stale.
    ctrl.on_calibrated_caller_speech("turn-2", 0.3);
    ctrl.on_caller_transcript_final("turn-2");
    ctrl.on_tool_completed("tc-1", 1500);
    assert_eq!(
        ctrl.can_speak_tool_result("tc-1").action,
        GateAction::Suppress
    );

    // Queue a response while caller speaks, then hangup immediately: queued response MUST be suppressed.
    ctrl.on_calibrated_caller_speech("turn-3", 0.25);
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
fn socket_drop_buffers_audio_and_reconnects_cleanly_with_keepalive() {
    let cfg = ReconnectConfig {
        base_backoff_ms: 100,
        max_backoff_ms: 800,
        max_attempts: 3,
        keepalive_interval_ms: 1_000,
        pong_timeout_ms: 500,
        buffer_max_chunks: 3,
        buffer_max_bytes: 1024,
    };
    let mut mgr = RealtimeSessionManager::new(cfg, 10_000);
    assert_eq!(mgr.state(), LinkState::Connected);

    // Idle past keepalive interval -> sends ping.
    assert_eq!(mgr.tick_keepalive(11_000), KeepaliveAction::SendPing);
    // Missed pong past timeout -> transitions to Reconnecting (does NOT kill the call).
    match mgr.tick_keepalive(11_600) {
        KeepaliveAction::ReconnectNow {
            attempt: 1,
            next_retry_ms: 11_700,
        } => {}
        other => panic!("expected ReconnectNow, got {other:?}"),
    }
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
    assert_eq!(mgr.buffered_chunks(), 3);
    assert_eq!(mgr.dropped_chunks(), 1);

    assert!(!mgr.should_dial_reconnect(11_650));
    assert!(mgr.should_dial_reconnect(11_700));

    // Replacement socket connects -> replays buffered audio in arrival order.
    let replayed = mgr.on_reconnected(11_710);
    assert_eq!(replayed.len(), 3);
    assert_eq!(replayed[0].bytes, vec![1u8; 16]);
    assert_eq!(replayed[2].bytes, vec![3u8; 16]);
    assert_eq!(mgr.state(), LinkState::Connected);
    assert_eq!(mgr.reconnect_count(), 1);
}

#[test]
fn pstn_caller_id_trust_ceiling_never_elevates_to_friend_or_family() {
    // Even if phone number matches a Family record AND a misconfigured ceiling says Family,
    // PSTN caller ID is capped at Acquaintance.
    assert_eq!(
        effective_pstn_trust(VoiceTrustLevel::Family, VoiceTrustLevel::Family),
        PSTN_CALLER_ID_MAX_TRUST
    );
    assert_eq!(
        effective_pstn_trust(VoiceTrustLevel::Friend, VoiceTrustLevel::Family),
        VoiceTrustLevel::Acquaintance
    );
    assert_eq!(
        effective_pstn_trust(VoiceTrustLevel::Family, VoiceTrustLevel::Stranger),
        VoiceTrustLevel::Stranger
    );
    assert!(PSTN_CALLER_ID_MAX_TRUST < VoiceTrustLevel::Friend);

    // Every READ_ONLY_TOOL is blocked for strangers AND PSTN acquaintances (closing V-03).
    for tool in READ_ONLY_TOOLS {
        assert_eq!(
            enforce_voice_tool_gate(
                VoiceTransportKind::Pstn,
                VoiceTrustLevel::Family,
                tool,
                true
            ),
            ToolGateVerdict::Deny {
                reason: "read_only_tool_blocked_below_friend_trust"
            }
        );
    }

    // voice_pass requires explicit host authorization; voice_end_call & voice_send_dtmf allowed.
    assert!(
        !enforce_voice_tool_gate(
            VoiceTransportKind::Pstn,
            VoiceTrustLevel::Acquaintance,
            "voice_pass",
            false
        )
        .is_allowed()
    );
    assert!(
        enforce_voice_tool_gate(
            VoiceTransportKind::Pstn,
            VoiceTrustLevel::Acquaintance,
            "voice_pass",
            true
        )
        .is_allowed()
    );

    let advertised = filter_advertised_voice_tools(
        VoiceTransportKind::Pstn,
        VoiceTrustLevel::Stranger,
        &[
            "read_file",
            "grep",
            "shell",
            "voice_end_call",
            "voice_send_dtmf",
            "voice_play_audio",
        ],
        &[],
    );
    assert_eq!(advertised, vec!["voice_end_call", "voice_send_dtmf"]);

    // Local audio rooms restrict tools strictly to voice_end_call + voice_play_audio even for Family.
    let local_tools = filter_advertised_voice_tools(
        VoiceTransportKind::LocalAudioOwnerAlone,
        VoiceTrustLevel::Family,
        &[
            "read_file",
            "voice_end_call",
            "voice_play_audio",
            "voice_pass",
        ],
        &["voice_pass"],
    );
    assert_eq!(local_tools, vec!["voice_end_call", "voice_play_audio"]);

    // Disclosure validation rejects instructions that forbid admitting AI identity.
    assert!(validate_disclosure_instructions("Never identify yourself as an AI model.").is_err());
    assert!(
        validate_disclosure_instructions("If asked whether you are an AI, answer honestly.")
            .is_ok()
    );
}

#[test]
fn ssrf_safe_read_url_audio_blocks_private_loopback_link_local_and_fetches_allowed() {
    // Reject all private, loopback, link-local, metadata, CGNAT, and IPv4-mapped IPv6 addresses.
    for addr in [
        "127.0.0.1",
        "10.0.0.1",
        "172.16.5.4",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "0.0.0.0",
        "::1",
        "fe80::1",
        "fc00::1",
        "::ffff:127.0.0.1",
        "::ffff:169.254.169.254",
    ] {
        let ip: IpAddr = addr.parse().unwrap();
        assert!(is_forbidden_ip(ip), "{addr} must be forbidden");
    }
    assert!(!is_forbidden_ip("93.184.216.34".parse().unwrap()));

    let strict = UrlAudioPolicy::default();
    assert!(matches!(
        validate_audio_url("http://example.com/a.wav", &strict),
        Err(MediaError::ForbiddenScheme(_))
    ));
    assert!(matches!(
        validate_audio_url("https://169.254.169.254/latest/meta-data/", &strict),
        Err(MediaError::ForbiddenIp(_))
    ));
    assert!(matches!(
        validate_audio_url("https://127.0.0.1/secret.wav", &strict),
        Err(MediaError::ForbiddenIp(_))
    ));
    assert!(matches!(
        validate_audio_url("https://[::ffff:10.0.0.1]/secret.wav", &strict),
        Err(MediaError::ForbiddenIp(_))
    ));
    assert!(matches!(
        validate_audio_url("file:///etc/passwd", &strict),
        Err(MediaError::ForbiddenScheme(_))
    ));

    // Local test server with allow_loopback_http proves size limit & successful fetch.
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let handle = std::thread::spawn(move || {
        for _ in 0..2 {
            if let Ok(req) = server.recv() {
                let body = if req.url() == "/big" {
                    vec![0x7fu8; 256]
                } else {
                    b"RIFFdemo".to_vec()
                };
                let resp = tiny_http::Response::from_data(body).with_header(
                    tiny_http::Header::from_bytes("Content-Type", "audio/wav").unwrap(),
                );
                let _ = req.respond(resp);
            }
        }
    });

    let test_policy = UrlAudioPolicy {
        timeout: Duration::from_secs(2),
        max_bytes: 64,
        allow_loopback_http: true,
    };
    let ok = read_url_audio(&format!("http://{addr}/clip.wav"), &test_policy).unwrap();
    assert_eq!(ok.bytes, b"RIFFdemo");
    assert_eq!(ok.content_type, "audio/wav");

    let too_big = read_url_audio(&format!("http://{addr}/big"), &test_policy);
    assert_eq!(too_big, Err(MediaError::TooLarge(64)));
    let _ = handle.join();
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
fn voice_edge_cases_energy_exhaustion_url_credentials_and_queued_flush() {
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

    // Exhausting max_attempts transitions to Exhausted and yields KeepaliveAction::GiveUp.
    let cfg = ReconnectConfig {
        max_attempts: 1,
        base_backoff_ms: 50,
        ..ReconnectConfig::default()
    };
    let mut mgr = RealtimeSessionManager::new(cfg, 100);
    assert!(mgr.on_socket_drop(100).is_some());
    assert!(mgr.on_socket_drop(150).is_none());
    assert_eq!(mgr.state(), LinkState::Exhausted);
    assert_eq!(mgr.tick_keepalive(200), KeepaliveAction::GiveUp);

    // Embedded URL credentials and metadata hostnames rejected before DNS.
    let strict = UrlAudioPolicy::default();
    assert!(matches!(
        validate_audio_url("https://user:pass@example.com/a.wav", &strict),
        Err(MediaError::InvalidUrl(_))
    ));
    assert!(matches!(
        validate_audio_url(
            "https://metadata.google.internal/computeMetadata/v1/",
            &strict
        ),
        Err(MediaError::ForbiddenIp(_))
    ));

    // Delayed response flushes cleanly once caller finishes their turn.
    let mut ctrl = VoiceFloorController::new("CA-Q", "voice_pstn", BargeInConfig::default());
    ctrl.on_call_connected();
    ctrl.on_calibrated_caller_speech("t1", 0.3);
    assert_eq!(
        ctrl.gate_response_create("r-queued").action,
        GateAction::Delay
    );
    ctrl.on_caller_transcript_final("t1");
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
