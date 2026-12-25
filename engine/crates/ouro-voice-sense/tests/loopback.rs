//! The floor while a caller talks over a reply, and synthetic caller audio (20 ms mu-law frames,
//! as Twilio Media Streams delivers them) through the Realtime session manager.

use ouro_voice_sense::floor::{
    GateAction, VoiceFloorController, VoiceFloorOwner, VoiceFloorPhase, pcm16_to_mulaw,
};
use ouro_voice_sense::reconnect::{RealtimeSessionManager, ReconnectConfig};
use serde_json::json;
use std::f64::consts::TAU;

const SAMPLE_RATE: f64 = 8_000.0;
const FRAME_MS: u64 = 20;
const FRAME_SAMPLES: usize = 160;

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
                    pcm16_to_mulaw((wave * peak) as i16)
                })
                .collect()
        })
        .collect()
}

fn speaking_floor(call_id: &str, response_id: &str) -> VoiceFloorController {
    let mut floor = VoiceFloorController::new(call_id, "voice_pstn");
    floor.set_stream_sid("MZ-LOOP");
    floor.on_call_connected();
    assert!(floor.gate_response_create(response_id).allowed);
    assert!(floor.on_assistant_speech_started(response_id).allowed);
    floor
}

#[test]
fn host_response_cancel_after_barge_in_keeps_the_floor_with_the_talking_caller() {
    let mut floor = speaking_floor("CA-HOST", "resp-1");
    let cancel = floor
        .on_caller_speech_started("item-1")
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

    // Words transcribed while they are already saying more don't free it either. Once the last
    // of them are, the assistant may answer.
    assert!(floor.on_caller_speech_started("item-2").is_none());
    floor.on_caller_transcript_final("item-1");
    assert_eq!(floor.owner(), VoiceFloorOwner::Caller);
    floor.on_caller_transcript_final("item-2");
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
    let sip = VoiceFloorController::new("SIP-1", "voice_sip");
    assert_eq!(sip.clear_frame(), None);
}

#[test]
fn synthetic_caller_audio_reaches_the_model_leg_intact_across_a_socket_drop() {
    let mut link = RealtimeSessionManager::new(ReconnectConfig::default());
    let audio = voiced_frames(50, 9_000.0);
    let mut model_heard: Vec<u8> = Vec::new();
    let mut seqs = Vec::new();
    for (i, frame) in audio.iter().enumerate() {
        let now = i as u64 * FRAME_MS;
        if i == 20 {
            assert!(link.on_socket_drop(now).is_some());
        }
        if i == 35 {
            for chunk in link.on_reconnected() {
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
