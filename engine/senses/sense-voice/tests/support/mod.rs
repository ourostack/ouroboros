//! Test-only media actuator and helpers shared by the sense-voice integration tests.
//! Nothing here ships in the `sense-voice` binary.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::{Frame, RpcError};
use ouro_voice_sense::reconnect::AudioChunk;
use sense_voice::CallControlSink;
use serde_json::{Value, json};
use std::f64::consts::TAU;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An address that refuses every connection for as long as this is kept. It is the near end of an
/// open connection, so no listener is handed its port, as one could be if the port were only found
/// free and let go. A port that is bound and never listens won't do: macOS leaves callers waiting.
pub struct RefusingAddress {
    near: TcpStream,
    _far: TcpListener,
}

impl RefusingAddress {
    pub fn hold() -> Self {
        let far = TcpListener::bind("127.0.0.1:0").unwrap();
        let near = TcpStream::connect(far.local_addr().unwrap()).unwrap();
        Self { near, _far: far }
    }

    pub fn addr(&self) -> SocketAddr {
        self.near.local_addr().unwrap()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackState {
    Playing,
    Stopped,
}

/// One assistant reply as the caller would hear it on the loopback leg.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playback {
    pub call_id: String,
    pub response_id: String,
    pub text: String,
    pub state: PlaybackState,
}

/// A loopback media leg for tests. It "plays" assistant speech by recording it, receives caller
/// audio as the model would, and records every call-control effect, so tests can check what the
/// caller heard and what the model heard. A `clear` frame or a hangup stops everything playing
/// on the call; a `response.cancel` stops the reply it names.
#[derive(Default)]
pub struct RecordingCallControl {
    playback: Mutex<Vec<Playback>>,
    caller_audio: Mutex<Vec<(String, AudioChunk)>>,
    events: Mutex<Vec<String>>,
    fail_next_speech: Mutex<Option<RpcError>>,
    fail_next_hangup: Mutex<Option<RpcError>>,
    hold_next_speech: Mutex<Option<(Sender<String>, Receiver<()>)>>,
}

impl RecordingCallControl {
    pub fn events(&self) -> Vec<String> {
        lock(&self.events).clone()
    }

    pub fn playback(&self) -> Vec<Playback> {
        lock(&self.playback).clone()
    }

    /// Replies still audible on the call.
    pub fn playing(&self, call_id: &str) -> Vec<Playback> {
        self.playback()
            .into_iter()
            .filter(|p| p.call_id == call_id && p.state == PlaybackState::Playing)
            .collect()
    }

    /// Caller audio the model leg received for the call, in arrival order.
    pub fn caller_audio(&self, call_id: &str) -> Vec<AudioChunk> {
        lock(&self.caller_audio)
            .iter()
            .filter(|(id, _)| id == call_id)
            .map(|(_, chunk)| chunk.clone())
            .collect()
    }

    /// Makes the next `speak` fail with `err`, as a dropped leg would.
    pub fn fail_next_speech(&self, err: RpcError) {
        *lock(&self.fail_next_speech) = Some(err);
    }

    /// Makes the next `hangup` fail with `err`, as Twilio refusing it would.
    pub fn fail_next_hangup(&self, err: RpcError) {
        *lock(&self.fail_next_hangup) = Some(err);
    }

    /// Holds the next `speak` before it reaches the model: `.0` hears its id once it got there, and
    /// sending on `.1` lets it go.
    pub fn hold_next_speech(&self) -> (Receiver<String>, Sender<()>) {
        let (there, reached) = channel();
        let (go, wait) = channel();
        *lock(&self.hold_next_speech) = Some((there, wait));
        (reached, go)
    }

    fn push(&self, entry: String) {
        lock(&self.events).push(entry);
    }

    fn stop_playback(&self, call_id: &str, response_id: Option<&str>) {
        for p in lock(&self.playback).iter_mut() {
            if p.call_id == call_id && response_id.is_none_or(|id| p.response_id == id) {
                p.state = PlaybackState::Stopped;
            }
        }
    }
}

impl CallControlSink for RecordingCallControl {
    fn media_actuator(&self) -> Option<&str> {
        Some("loopback")
    }

    fn speak(&self, call_id: &str, response_id: &str, text: &str) -> Result<(), RpcError> {
        if let Some(err) = lock(&self.fail_next_speech).take() {
            self.push(format!("speak_failed:{call_id}:{response_id}"));
            return Err(err);
        }
        let held = lock(&self.hold_next_speech).take();
        if let Some((there, wait)) = held {
            there.send(response_id.into()).unwrap();
            wait.recv().unwrap();
        }
        lock(&self.playback).push(Playback {
            call_id: call_id.into(),
            response_id: response_id.into(),
            text: text.into(),
            state: PlaybackState::Playing,
        });
        self.push(format!("speak:{call_id}:{text}"));
        Ok(())
    }

    fn forward_caller_audio(&self, call_id: &str, chunk: &AudioChunk) -> Result<(), RpcError> {
        lock(&self.caller_audio).push((call_id.into(), chunk.clone()));
        Ok(())
    }

    fn cancel_response(
        &self,
        call_id: &str,
        cancel_frame: &Value,
        clear_frame: Option<&Value>,
    ) -> Result<(), RpcError> {
        let response_id = cancel_frame.get("response_id").and_then(Value::as_str);
        self.push(format!("cancel:{call_id}:{}", response_id.unwrap_or("-")));
        match clear_frame {
            Some(clear) => {
                let sid = clear.get("streamSid").and_then(Value::as_str);
                self.push(format!("clear:{call_id}:{}", sid.unwrap_or("-")));
                self.stop_playback(call_id, None);
            }
            None => self.stop_playback(call_id, response_id),
        }
        Ok(())
    }

    fn send_dtmf(&self, call_id: &str, digits: &str) -> Result<(), RpcError> {
        self.push(format!("dtmf:{call_id}:{digits}"));
        Ok(())
    }

    fn transfer_call(
        &self,
        call_id: &str,
        target: &str,
        warm_transfer: bool,
    ) -> Result<(), RpcError> {
        self.push(format!("pass:{call_id}:{target}:{warm_transfer}"));
        Ok(())
    }

    fn hangup(&self, call_id: &str, reason: &str) -> Result<(), RpcError> {
        if let Some(err) = lock(&self.fail_next_hangup).take() {
            return Err(err);
        }
        self.push(format!("hangup:{call_id}:{reason}"));
        self.stop_playback(call_id, None);
        Ok(())
    }
}

/// Polls `check` until it holds or `timeout` passes.
pub fn wait_until(timeout: Duration, mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if check() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Waits for the plugin's response to host request `id`, skipping heartbeats and other frames.
pub fn recv_response(host: &MockHost, id: u64, timeout: Duration) -> Result<Value, RpcError> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_else(|| panic!("no response to request {id}"));
        match host.recv(left) {
            Some(Frame::Response { id: got, outcome }) if got == id => return outcome,
            Some(_) => {}
            None => panic!("no response to request {id}"),
        }
    }
}

/// G.711 mu-law encoder.
pub use ouro_voice_sense::floor::pcm16_to_mulaw as encode_mulaw;

/// `frames` 20 ms frames (160 samples at 8 kHz) of a voiced, speech-like signal peaking at
/// `peak`: a 180 Hz fundamental with two harmonics.
pub fn voiced_frames(frames: usize, peak: f64) -> Vec<Vec<u8>> {
    (0..frames)
        .map(|f| {
            (0..160)
                .map(|i| {
                    let t = (f * 160 + i) as f64 / 8_000.0;
                    let wave = 0.6 * (TAU * 180.0 * t).sin()
                        + 0.3 * (TAU * 360.0 * t).sin()
                        + 0.1 * (TAU * 540.0 * t).sin();
                    encode_mulaw((wave * peak) as i16)
                })
                .collect()
        })
        .collect()
}

/// A Twilio Media Streams `media` frame carrying `mulaw`.
pub fn media_frame(mulaw: &[u8]) -> Value {
    json!({"event": "media", "media": {"payload": STANDARD.encode(mulaw)}})
}

/// The `OuroToken` parameter value in `<Stream>` TwiML.
pub fn twiml_token(twiml: &str) -> String {
    let start = twiml
        .find("name=\"OuroToken\" value=\"")
        .map(|i| i + "name=\"OuroToken\" value=\"".len())
        .unwrap_or_else(|| panic!("no OuroToken in {twiml}"));
    let end = twiml[start..]
        .find('"')
        .map(|i| i + start)
        .unwrap_or_else(|| panic!("unterminated OuroToken in {twiml}"));
    twiml[start..end].to_string()
}
