//! Barge-in and audio-to-model loopback with synthetic caller audio: real G.711 mu-law frames
//! (20 ms, 8 kHz) go through the floor controller and the Realtime session manager exactly as
//! Twilio Media Streams delivers them, so the thresholds and the replay are proven on audio
//! rather than on hand-picked energy numbers.

use ouro_voice_sense::floor::{
    BargeInConfig, GateAction, VoiceFloorController, VoiceFloorOwner, VoiceFloorPhase,
    mulaw_to_pcm16,
};
use ouro_voice_sense::reconnect::{RealtimeSessionManager, ReconnectConfig};
use serde_json::json;
use std::f64::consts::TAU;

const SAMPLE_RATE: f64 = 8_000.0;
const FRAME_MS: u64 = 20;
const FRAME_SAMPLES: usize = 160;

/// G.711 mu-law encoder, the inverse of `mulaw_to_pcm16`.
fn encode_mulaw(sample: i16) -> u8 {
    const BIAS: i32 = 0x84;
    const CLIP: i32 = 32_635;
    let linear = i32::from(sample);
    let sign = if linear < 0 { 0x80 } else { 0x00 };
    let magnitude = linear.abs().min(CLIP) + BIAS;
    let mut exponent = 7;
    while exponent > 0 && magnitude & (1 << (exponent + 7)) == 0 {
        exponent -= 1;
    }
    let mantissa = (magnitude >> (exponent + 3)) & 0x0f;
    !((sign | (exponent << 4) | mantissa) as u8)
}

/// `frames` 20 ms frames of a voiced, speech-like signal: a 180 Hz fundamental with two
/// harmonics, peaking at `peak` (linear 16-bit amplitude).
fn voiced_frames(frames: usize, peak: f64) -> Vec<Vec<u8>> {
    (0..frames)
        .map(|f| {
            (0..FRAME_SAMPLES)
                .map(|i| {
                    let t = (f * FRAME_SAMPLES + i) as f64 / SAMPLE_RATE;
                    let wave = 0.6 * (TAU * 180.0 * t).sin()
                        + 0.3 * (TAU * 360.0 * t).sin()
                        + 0.1 * (TAU * 540.0 * t).sin();
                    encode_mulaw((wave * peak) as i16)
                })
                .collect()
        })
        .collect()
}

/// `frames` 20 ms frames of low line hiss (deterministic pseudo-random, within `+-amplitude`).
fn hiss_frames(frames: usize, amplitude: i32) -> Vec<Vec<u8>> {
    let mut state: u32 = 0x2545_f491;
    (0..frames)
        .map(|_| {
            (0..FRAME_SAMPLES)
                .map(|_| {
                    state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let unit = i32::try_from(state >> 16).unwrap_or(0) % (2 * amplitude + 1);
                    encode_mulaw(i16::try_from(unit - amplitude).unwrap_or(0))
                })
                .collect()
        })
        .collect()
}

fn speaking_floor(call_id: &str, response_id: &str) -> VoiceFloorController {
    let mut floor = VoiceFloorController::new(call_id, "voice_pstn", BargeInConfig::default());
    floor.set_stream_sid("MZ-LOOP");
    floor.on_call_connected();
    assert!(floor.gate_response_create(response_id).allowed);
    assert!(floor.on_assistant_speech_started(response_id).allowed);
    floor
}

#[test]
fn mulaw_encoder_round_trips_through_the_decoder_within_quantization() {
    for sample in [
        -32_000i16, -8_000, -1_000, -100, 0, 100, 1_000, 8_000, 32_000,
    ] {
        let decoded = i32::from(mulaw_to_pcm16(encode_mulaw(sample)));
        let step = (i32::from(sample).abs() / 16).max(8);
        assert!(
            (decoded - i32::from(sample)).abs() <= step,
            "{sample} decoded to {decoded}"
        );
    }
}

#[test]
fn synthetic_speech_over_playback_barges_in_after_160_ms_while_hiss_and_clicks_never_do() {
    let mut floor = speaking_floor("CA-SYN", "resp-1");

    // Two seconds of line hiss under the reply never interrupts it.
    for frame in hiss_frames(100, 400) {
        assert!(
            floor
                .on_caller_mulaw_frame(&frame, FRAME_MS, "turn-hiss")
                .is_none()
        );
    }
    // One loud 20 ms click, then 140 ms of near-silence, never interrupts it either.
    let click = voiced_frames(1, 30_000.0);
    assert!(
        floor
            .on_caller_mulaw_frame(&click[0], FRAME_MS, "turn-click")
            .is_none()
    );
    for frame in hiss_frames(7, 50) {
        assert!(
            floor
                .on_caller_mulaw_frame(&frame, FRAME_MS, "turn-click")
                .is_none()
        );
    }
    assert_eq!(floor.active_response_id(), Some("resp-1"));
    assert_eq!(floor.phase(), VoiceFloorPhase::Speaking);
    assert_eq!(floor.barge_in_count(), 0);

    // Sustained speech interrupts on the frame that completes 160 ms of it (8 x 20 ms).
    let speech = voiced_frames(12, 12_000.0);
    let (heard_frames, cancel) = speech
        .iter()
        .enumerate()
        .find_map(|(i, frame)| {
            floor
                .on_caller_mulaw_frame(frame, FRAME_MS, "turn-speech")
                .map(|c| (i + 1, c))
        })
        .expect("sustained caller speech must barge in");
    assert_eq!(heard_frames, 8);
    assert_eq!(cancel.response_id.as_deref(), Some("resp-1"));
    assert_eq!(
        cancel.realtime_cancel_frame,
        json!({"type": "response.cancel", "response_id": "resp-1"})
    );
    assert_eq!(
        cancel.twilio_clear_frame,
        Some(json!({"event": "clear", "streamSid": "MZ-LOOP"}))
    );
    assert_eq!(cancel.host_event.call_id, "CA-SYN");
    assert_eq!(cancel.host_event.transport, "voice_pstn");
    assert!(cancel.energy >= BargeInConfig::default().rms_threshold);

    // Playback is over and the caller holds the floor: a new reply waits for their turn.
    assert_eq!(floor.active_response_id(), None);
    assert_eq!(floor.owner(), VoiceFloorOwner::Caller);
    assert_eq!(floor.phase(), VoiceFloorPhase::Interrupted);
    assert_eq!(floor.barge_in_count(), 1);
    assert_eq!(
        floor.gate_response_create("resp-2").action,
        GateAction::Delay
    );
}

#[test]
fn host_response_cancel_after_barge_in_keeps_the_floor_with_the_talking_caller() {
    let mut floor = speaking_floor("CA-HOST", "resp-1");
    let cancel = floor
        .on_calibrated_caller_speech("turn-2", 0.3)
        .expect("caller speech over a reply barges in");
    assert_eq!(cancel.response_id.as_deref(), Some("resp-1"));

    // The host answers `sense.barge_in` by cancelling the turn and sending `response.cancel`
    // back. That must not hand the floor away from a caller who is still talking.
    let frame = floor.cancel_active_response(None);
    assert_eq!(frame, json!({"type": "response.cancel"}));
    assert_eq!(floor.owner(), VoiceFloorOwner::Caller);
    assert_eq!(floor.phase(), VoiceFloorPhase::Interrupted);
    assert_eq!(
        floor.gate_response_create("resp-early").action,
        GateAction::Delay
    );

    // Once the caller's words are transcribed, the assistant may answer.
    floor.on_caller_transcript_final("turn-2");
    assert!(floor.gate_response_create("resp-answer").allowed);
}

#[test]
fn cancelling_another_response_leaves_the_playing_reply_holding_the_floor() {
    let mut floor = speaking_floor("CA-OTHER", "resp-1");
    assert_eq!(
        floor.clear_frame(),
        Some(json!({"event": "clear", "streamSid": "MZ-LOOP"}))
    );

    let stale = floor.cancel_active_response(Some("resp-stale"));
    assert_eq!(
        stale,
        json!({"type": "response.cancel", "response_id": "resp-stale"})
    );
    assert_eq!(floor.active_response_id(), Some("resp-1"));
    assert_eq!(floor.owner(), VoiceFloorOwner::Assistant);
    assert_eq!(floor.phase(), VoiceFloorPhase::Speaking);

    // Cancelling the reply that is actually playing releases the floor.
    let current = floor.cancel_active_response(None);
    assert_eq!(
        current,
        json!({"type": "response.cancel", "response_id": "resp-1"})
    );
    assert_eq!(floor.active_response_id(), None);
    assert_eq!(floor.owner(), VoiceFloorOwner::None);
    assert_eq!(floor.phase(), VoiceFloorPhase::Listening);
    assert!(floor.gate_response_create("resp-2").allowed);

    // A floor without a Twilio stream (OpenAI SIP) has no `clear` frame to send.
    let sip = VoiceFloorController::new("SIP-1", "voice_sip", BargeInConfig::default());
    assert_eq!(sip.clear_frame(), None);
}

#[test]
fn synthetic_caller_audio_reaches_the_model_leg_intact_across_a_socket_drop() {
    let mut link = RealtimeSessionManager::new(ReconnectConfig::default(), 0);
    let audio = voiced_frames(50, 9_000.0);
    let mut model_heard: Vec<u8> = Vec::new();
    let mut seqs = Vec::new();
    for (i, frame) in audio.iter().enumerate() {
        let now = i as u64 * FRAME_MS;
        if i == 20 {
            assert!(link.on_socket_drop(now).is_some());
        }
        if i == 35 {
            for chunk in link.on_reconnected(now) {
                seqs.push(chunk.seq);
                model_heard.extend(chunk.bytes);
            }
        }
        if let Some(chunk) = link.on_inbound_audio(frame.clone(), FRAME_MS, now) {
            seqs.push(chunk.seq);
            model_heard.extend(chunk.bytes);
        }
    }

    // Every byte the caller said reached the model once, in order, despite the 300 ms drop.
    assert_eq!(model_heard, audio.concat());
    assert_eq!(seqs, (1..=50).collect::<Vec<u64>>());
    assert_eq!(link.reconnect_count(), 1);
    assert_eq!(link.dropped_chunks(), 0);
}
