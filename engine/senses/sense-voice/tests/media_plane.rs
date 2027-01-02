//! The live media plane end to end: a fake Twilio dials in over `/media-stream`, the sense
//! bridges the call to a fake OpenAI Realtime server, and the host (MockHost) hears the caller
//! and speaks through the model. Hang-up and transfer reach a fake Twilio REST API.

use crate::support::{RefusingAddress, recv_response, voiced_frames, wait_until};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ouro_sense_sdk::polled::PolledStream;
use ouro_sense_sdk::testing::{MockConnector, MockHost};
use ouro_sense_sdk::{
    ActionAuthorize, ActionName, ActionRequest, Decision, Frame, Limits, MemorySink, NullSink,
    OutboundKind, OutboundParams, RpcError, code, method, now_ms,
};
use ouro_voice_sense::control::{dtmf_mulaw, voice_action_capabilities};
use ouro_voice_sense::floor::{mulaw_to_pcm16, pcm16_to_mulaw};
use ouro_voice_sense::reconnect::ReconnectConfig;
use sense_voice::bridge::{
    BridgeConfig, CredentialProblem, FALLBACK_URL, MEDIA_ACTUATOR, TwilioRealtimeBridge,
    set_fallbacks, verify_credentials,
};
use sense_voice::dial::{OUTCOME_WAIT, RING_SECONDS};
use sense_voice::echo::{LAG, TRIP_MARK};
use sense_voice::http::{
    HttpListener, HttpRequest, HttpResponse, HttpService, Incoming, read_request, write_response,
};
use sense_voice::media_stream::websocket_accept;
use sense_voice::opening::greeting;
use sense_voice::speech::ToPhone;
use sense_voice::twilio::{compute_twilio_signature, parse_form_urlencoded, stream_failure_twiml};
use sense_voice::{CallControlSink, CallLeg, UnconfiguredCallControl, VoiceConfig, VoiceSense};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tungstenite::protocol::Role;
use tungstenite::{Message, WebSocket};

const TWILIO_TOKEN: &str = "twilio-secret-key";
const ACCOUNT_SID: &str = "AC123";
const OPENAI_KEY: &str = "sk-test";
const BASE_URL: &str = "https://voice.example.test";
const WAIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(5);

/// One Twilio REST call: (method, path, form body).
type RestCall = (String, String, BTreeMap<String, String>);

struct HeldHandshake {
    entered: Sender<()>,
    release: Receiver<()>,
}

struct HeldSpeech {
    arrived: Sender<()>,
    release: Receiver<()>,
}

/// How the speech model answers one request. Without one it says [`spoken`] at once.
enum Said {
    Whole,
    Outage,
    NoSound,
    /// As long as [`spoken`], with nothing in it.
    Silence,
    /// Half of [`spoken`], and the rest once the test says so.
    Halfway(Receiver<()>),
    /// Half of [`spoken`], then a dropped connection.
    BrokenOff,
    /// An outage, once the test says so.
    LateOutage(Receiver<()>),
    /// An audible opening, then a few samples now and then while anyone listens.
    Trickle,
    /// Sent on to this address.
    Elsewhere(String),
}

/// A fake of the clouds the media plane talks to: OpenAI (`/v1/models/...` and the `/v1/realtime`
/// websocket), an Azure OpenAI resource with the deployments `rt`, `ears` and `tts`, answering as
/// the real one did on 2026-12-25 and 2026-12-28, and Twilio's REST API.
#[derive(Default)]
struct FakeCloud {
    /// Every frame the sense sent to a Realtime session, in order.
    model_frames: Mutex<Vec<Value>>,
    /// Every Twilio REST call: (method, path, form body).
    rest: Mutex<Vec<RestCall>>,
    /// Pushes events into the current Realtime session.
    push: Mutex<Option<Sender<Value>>>,
    handshake: Mutex<Option<HeldHandshake>>,
    sessions: AtomicUsize,
    closed_sessions: AtomicUsize,
    /// Drop the current Realtime socket without a close frame.
    drop_now: AtomicBool,
    /// Leave the next reply without `response.done`, as if it were still playing.
    hold_next_reply: AtomicBool,
    /// Refuse the next `response.create` with an error naming its event id.
    refuse_next_reply: AtomicBool,
    /// Leave the next `response.create` unanswered; the test sends the answer itself.
    ignore_next_reply: AtomicBool,
    replies: AtomicUsize,
    /// Answer every new Realtime session with 503, as an outage would.
    refuse_sessions: AtomicBool,
    /// What the speech model was asked to say, in order.
    speech: Mutex<Vec<Value>>,
    held_speech: Mutex<Option<HeldSpeech>>,
    speech_answers: Mutex<VecDeque<Said>>,
    /// Calls placed through `Calls.json`, which names each `CA-OUT<n>`.
    placed: AtomicUsize,
    /// The configured Voice webhook for the account's number.
    voice_url: Mutex<Option<String>>,
    /// The account's numbers, in place of the two it has otherwise.
    numbers: Mutex<Option<Value>>,
    caller_id_lookup: Mutex<Option<HeldHandshake>>,
}

impl FakeCloud {
    fn start() -> (Arc<Self>, SocketAddr) {
        let cloud = Arc::new(Self::default());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let c = Arc::clone(&cloud);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let c = Arc::clone(&c);
                std::thread::spawn(move || c.serve(stream));
            }
        });
        (cloud, addr)
    }

    fn set_voice_url(&self, url: String) {
        *self.voice_url.lock().unwrap() = Some(url);
    }

    fn serve(&self, mut stream: TcpStream) {
        match read_request(&mut stream, 1 << 20) {
            Ok(Incoming::Request(req)) => {
                let auth = req.header("Authorization").unwrap_or("").to_string();
                let twilio_ok = auth
                    == format!(
                        "Basic {}",
                        STANDARD.encode(format!("{ACCOUNT_SID}:{TWILIO_TOKEN}"))
                    );
                let path = req.path().to_string();
                if path == "/openai/v1/audio/speech" {
                    let asked = serde_json::from_slice(&req.body).unwrap();
                    self.say(&mut stream, req.header("api-key"), asked);
                    return;
                }
                let status = if path == "/openai/v1/audio/transcriptions" {
                    let asked: Value = serde_json::from_slice(&req.body).unwrap();
                    match (req.header("api-key"), asked["model"].as_str()) {
                        (Some(OPENAI_KEY), Some("ears")) => 400,
                        (Some(OPENAI_KEY), _) => 404,
                        _ => 401,
                    }
                } else if path.starts_with("/v1/models/") {
                    if auth != format!("Bearer {OPENAI_KEY}") {
                        401
                    } else if path == "/v1/models/gpt-realtime" {
                        200
                    } else {
                        404
                    }
                } else if !twilio_ok {
                    401
                } else if path == format!("/2010-04-01/Accounts/{ACCOUNT_SID}.json") {
                    200
                } else if path.contains("/Calls/CA-GONE") {
                    404
                } else {
                    200
                };
                if path.contains("/Calls") || path.contains("/IncomingPhoneNumbers/") {
                    let form = url::form_urlencoded::parse(&req.body)
                        .map(|(k, v)| (k.into_owned(), v.into_owned()))
                        .collect();
                    self.rest
                        .lock()
                        .unwrap()
                        .push((req.method, path.clone(), form));
                }
                let body = if status == 404 {
                    json!({"message": "The requested resource was not found"})
                } else if path.ends_with("/IncomingPhoneNumbers.json") {
                    if let Some(held) = self.caller_id_lookup.lock().unwrap().take() {
                        held.entered.send(()).unwrap();
                        held.release.recv_timeout(WAIT).unwrap();
                    }
                    let set = self.numbers.lock().unwrap().clone();
                    set.unwrap_or_else(|| json!({"incoming_phone_numbers": [
                        {"phone_number": "+15550000", "voice_url": "https://other.example.test/incoming"},
                        {"phone_number": "+15550199", "voice_url": self
                            .voice_url
                            .lock()
                            .unwrap()
                            .clone()
                            .unwrap_or_else(|| format!("{BASE_URL}/incoming"))},
                    ]}))
                } else if path.ends_with("/Calls.json") {
                    let n = self.placed.fetch_add(1, Ordering::SeqCst) + 1;
                    json!({"sid": format!("CA-OUT{n}")})
                } else {
                    json!({})
                };
                let _ = write_response(
                    &mut stream,
                    &sense_voice::http::HttpResponse::new(
                        status,
                        "application/json",
                        body.to_string().into_bytes(),
                    ),
                );
            }
            Ok(Incoming::Upgrade { request, leftover }) => {
                let model = request.query_param("model");
                let bearer = request.header("Authorization");
                let refusal = match (request.path(), request.header("api-key")) {
                    ("/v1/realtime", None) => {
                        assert_eq!(model.as_deref(), Some("gpt-realtime"));
                        (bearer != Some("Bearer sk-test")).then_some(401)
                    }
                    ("/voice-live/realtime", Some(OPENAI_KEY)) => {
                        assert_eq!(request.query_param("api-version").as_deref(), Some("v1"));
                        assert_eq!(model.as_deref(), Some("gpt-realtime-2.1"));
                        None
                    }
                    ("/openai/v1/realtime", Some(key)) => {
                        assert_eq!(bearer, None, "Azure would put it in an address");
                        match model.as_deref() {
                            _ if key != OPENAI_KEY => Some(401),
                            Some("rt") => None,
                            _ => Some(400),
                        }
                    }
                    other => panic!("asked for {other:?}"),
                };
                if self.refuse_sessions.load(Ordering::SeqCst) {
                    let _ = write_response(
                        &mut stream,
                        &sense_voice::http::HttpResponse::text(503, "outage"),
                    );
                    return;
                }
                if let Some(status) = refusal {
                    let refused = sense_voice::http::HttpResponse::text(status, "refused");
                    let _ = write_response(&mut stream, &refused);
                    return;
                }
                let key = request.header("Sec-WebSocket-Key").unwrap();
                let head = format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                    websocket_accept(key)
                );
                let gate = self.handshake.lock().unwrap().take();
                if let Some(gate) = gate {
                    gate.entered.send(()).unwrap();
                    gate.release.recv_timeout(WAIT).unwrap();
                }
                stream.write_all(head.as_bytes()).unwrap();
                stream.set_read_timeout(Some(POLL)).unwrap();
                let ws = WebSocket::from_partially_read(
                    PolledStream::new(stream),
                    leftover,
                    Role::Server,
                    None,
                );
                self.realtime_session(ws);
            }
            Err(_) => {}
        }
    }

    fn say(&self, stream: &mut TcpStream, key: Option<&str>, asked: Value) {
        let refusal = match (key, &asked["model"], &asked["voice"], &asked["input"]) {
            (Some(OPENAI_KEY), model, _, _) if model == "rt" => Some((400, json!({}))),
            (Some(OPENAI_KEY), model, _, _) if model != "tts" => Some((404, json!({}))),
            (Some(OPENAI_KEY), _, voice, _) if voice != "cedar" => {
                Some((400, json!({"error": {"param": "voice"}})))
            }
            (Some(OPENAI_KEY), _, _, input) if input == "" => {
                Some((400, json!({"error": {"param": "input"}})))
            }
            (Some(OPENAI_KEY), ..) => None,
            _ => Some((401, json!({}))),
        };
        let answer =
            |status, body| sense_voice::http::HttpResponse::new(status, "application/json", body);
        if let Some((status, why)) = refusal {
            let _ = write_response(stream, &answer(status, why.to_string().into_bytes()));
            return;
        }
        let said = self.speech_answers.lock().unwrap().pop_front();
        self.speech.lock().unwrap().push(asked);
        let held = self.held_speech.lock().unwrap().take();
        if let Some(held) = held {
            held.arrived.send(()).unwrap();
            held.release.recv_timeout(WAIT).unwrap();
        }
        let pcm = spoken();
        let (now, later) = pcm.split_at(pcm.len() / 2);
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", pcm.len());
        match said {
            None | Some(Said::Whole) => write_response(stream, &answer(200, pcm)).unwrap(),
            Some(Said::Outage) => write_response(stream, &answer(503, vec![])).unwrap(),
            Some(Said::Silence) => {
                write_response(stream, &answer(200, vec![0; pcm.len()])).unwrap()
            }
            Some(Said::NoSound) => write_response(stream, &answer(200, vec![])).unwrap(),
            Some(Said::BrokenOff) => {
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(now).unwrap();
            }
            Some(Said::LateOutage(go_on)) => {
                go_on.recv_timeout(2 * WAIT).unwrap();
                let _ = write_response(stream, &answer(503, vec![]));
            }
            Some(Said::Trickle) => {
                stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
                // This case tests falling behind after speech, not retrying before any is heard.
                stream.write_all(now).unwrap();
                while stream.write_all(&[0, 64, 0, 64, 0, 64]).is_ok() {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            Some(Said::Elsewhere(url)) => {
                let head =
                    format!("HTTP/1.1 302 Found\r\nLocation: {url}\r\nContent-Length: 0\r\n\r\n");
                stream.write_all(head.as_bytes()).unwrap();
            }
            Some(Said::Halfway(go_on)) => {
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(now).unwrap();
                go_on.recv_timeout(WAIT).unwrap();
                // A sense that stopped listening may have hung up.
                let _ = stream.write_all(later);
            }
        }
    }

    fn realtime_session(&self, mut ws: WebSocket<PolledStream>) {
        let (tx, rx) = mpsc::channel();
        *self.push.lock().unwrap() = Some(tx);
        self.sessions.fetch_add(1, Ordering::SeqCst);
        loop {
            if self.drop_now.swap(false, Ordering::SeqCst) {
                let _ = ws.get_ref().get_ref().shutdown(std::net::Shutdown::Both);
                return;
            }
            while let Ok(event) = rx.try_recv() {
                let _ = ws.send(Message::text(event.to_string()));
            }
            match ws.read() {
                Ok(Message::Text(text)) => {
                    let frame: Value = serde_json::from_str(text.as_str()).unwrap();
                    self.model_frames.lock().unwrap().push(frame.clone());
                    for reply in self.answer(&frame) {
                        let _ = ws.send(Message::text(reply.to_string()));
                    }
                }
                Ok(Message::Close(_)) => break,
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
        }
        self.closed_sessions.fetch_add(1, Ordering::SeqCst);
    }

    /// The model's answer to a `response.create`: created, one audio delta, and done.
    fn answer(&self, frame: &Value) -> Vec<Value> {
        if frame["type"] == "conversation.item.create" {
            return vec![json!({"type": "conversation.item.added", "item": frame["item"]})];
        }
        if frame["type"] == "session.update" {
            let ears = &frame["session"]["audio"]["input"]["transcription"]["model"];
            return vec![match ears.as_str() {
                Some("gpt-nope") => json!({"type": "error", "error": {"message": "no such model"}}),
                _ => json!({"type": "session.updated"}),
            }];
        }
        if frame["type"] != "response.create" {
            return vec![];
        }
        // The model's own turn to speak: the test plays it.
        if frame["response"].is_null() {
            return vec![];
        }
        if self.ignore_next_reply.swap(false, Ordering::SeqCst) {
            return vec![];
        }
        if self.refuse_next_reply.swap(false, Ordering::SeqCst) {
            return vec![json!({"type": "error", "error": {
                "type": "invalid_request_error",
                "message": "refused",
                "event_id": frame["event_id"],
            }})];
        }
        let n = self.replies.fetch_add(1, Ordering::SeqCst) + 1;
        let id = format!("rt-{n}");
        let mut out = vec![
            json!({"type": "response.created", "response": {
                "id": id, "metadata": frame["response"]["metadata"],
            }}),
            json!({"type": "response.output_audio.delta", "response_id": id,
                "delta": reply_audio(n)}),
        ];
        if !self.hold_next_reply.swap(false, Ordering::SeqCst) {
            out.push(
                json!({"type": "response.done", "response": {"id": id, "status": "completed"}}),
            );
        }
        out
    }

    fn push(&self, event: Value) {
        // The model's session opens while the call connects.
        assert!(wait_until(WAIT, || self.push.lock().unwrap().is_some()));
        self.push
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send(event)
            .unwrap();
    }

    fn frames_of(&self, ty: &str) -> Vec<Value> {
        self.model_frames
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f["type"] == ty)
            .cloned()
            .collect()
    }

    /// The caller's side as the model gets it, in mu-law.
    fn heard(&self) -> Vec<u8> {
        self.frames_of("input_audio_buffer.append")
            .iter()
            .flat_map(|f| STANDARD.decode(f["audio"].as_str().unwrap()).unwrap())
            .collect()
    }

    fn rest_calls(&self) -> Vec<RestCall> {
        self.rest.lock().unwrap().clone()
    }
}

/// `frames` as they reach the model: byte for byte, [`LAG`] behind.
fn a_moment_later(frames: &[Vec<u8>]) -> Vec<u8> {
    let mut heard = vec![0xff; LAG];
    heard.extend(frames.concat());
    heard.truncate(frames.concat().len());
    heard
}

/// The base64 mu-law the fake model "speaks" for its `n`th reply.
fn reply_audio(n: usize) -> String {
    STANDARD.encode(vec![n as u8; 160])
}

/// A tone as a speech model sends it: 24 kHz 16-bit PCM.
fn pcm_tone(hz: f32, samples: usize) -> Vec<u8> {
    (0..samples)
        .flat_map(|i| {
            let turn = std::f32::consts::TAU * hz * i as f32 / 24_000.0;
            ((turn.sin() * 10_000.0) as i16).to_le_bytes()
        })
        .collect()
}

/// What the fake speech model says: a fifth of a second.
fn spoken() -> Vec<u8> {
    pcm_tone(1_000.0, 4_800)
}

/// The mu-law bytes the caller was sent.
fn played(heard: &[Value]) -> usize {
    of_event(heard, "media")
        .iter()
        .map(|m| {
            let payload = m["media"]["payload"].as_str().unwrap();
            STANDARD.decode(payload).unwrap().len()
        })
        .sum()
}

/// Twilio's side of a Media Streams call.
struct TwilioPeer {
    ws: WebSocket<PolledStream>,
    heard: Vec<Value>,
}

impl TwilioPeer {
    fn connect(listen: SocketAddr) -> Self {
        let stream = PolledStream::new(TcpStream::connect(listen).unwrap());
        let (ws, resp) =
            tungstenite::client::client(format!("ws://{listen}/media-stream"), stream).unwrap();
        assert_eq!(resp.status(), 101);
        ws.get_ref().get_ref().set_read_timeout(Some(POLL)).unwrap();
        Self { ws, heard: vec![] }
    }

    fn send(&mut self, frame: &Value) {
        self.ws.send(Message::text(frame.to_string())).unwrap();
    }

    fn media(&mut self, mulaw: &[u8]) {
        self.send(&json!({"event": "media", "streamSid": "MZ1",
            "media": {"payload": STANDARD.encode(mulaw)}}));
    }

    fn acknowledge_mark(&mut self, host: &MockHost) {
        let mark = self.heard.last().unwrap().clone();
        assert_eq!(mark["event"], "mark");
        self.send(&mark);
        // The keypad event follows the mark on the same stream. Once the host sees it,
        // the sense has handled the mark, so the next reply must work on the first try.
        self.send(&json!({"event": "dtmf", "streamSid": "MZ1", "dtmf": {"digit": "1"}}));
        assert_eq!(inbound_text(host), "[DTMF 1]");
    }

    /// Waits until the sense has read all it was sent, or hung up: it answers a ping in turn.
    fn is_read(&mut self) {
        if self.ws.send(Message::Ping(Default::default())).is_err() {
            return;
        }
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            match self.ws.read() {
                Ok(Message::Pong(_) | Message::Close(_)) => return,
                Ok(Message::Text(t)) => self.heard.push(serde_json::from_str(t.as_str()).unwrap()),
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return,
            }
        }
        panic!("the sense never read it");
    }

    /// Reads until `done` holds for what the caller has heard so far. `false` if the socket
    /// closes first or time runs out.
    fn hear_until(&mut self, done: impl FnMut(&[Value]) -> bool) -> bool {
        self.hear_within(WAIT, done)
    }

    fn hear_within(&mut self, wait: Duration, done: impl FnMut(&[Value]) -> bool) -> bool {
        let deadline = Instant::now() + wait;
        self.hear_while(|_| Instant::now() < deadline, done)
    }

    fn hear_while(
        &mut self,
        mut may_read: impl FnMut(&[Value]) -> bool,
        mut done: impl FnMut(&[Value]) -> bool,
    ) -> bool {
        while may_read(&self.heard) {
            if done(&self.heard) {
                return true;
            }
            match self.ws.read() {
                Ok(Message::Text(t)) => self.heard.push(serde_json::from_str(t.as_str()).unwrap()),
                Ok(Message::Close(_)) => break,
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => panic!("the caller could not read the media stream: {e}"),
            }
        }
        // The last read can deliver the mark just as the deadline expires.
        done(&self.heard)
    }

    /// Whether the sense closed the stream.
    fn closed(&mut self) -> bool {
        self.closed_within(WAIT)
    }

    fn closed_within(&mut self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            match self.ws.read() {
                Ok(Message::Close(_)) => return true,
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return true,
            }
        }
        false
    }
}

fn of_event<'a>(heard: &'a [Value], event: &str) -> Vec<&'a Value> {
    heard.iter().filter(|f| f["event"] == event).collect()
}

fn heard_mark(heard: &[Value], name: &str) -> bool {
    heard
        .iter()
        .any(|m| m["event"] == "mark" && m["streamSid"] == "MZ1" && m["mark"]["name"] == name)
}

fn bridge_config(cloud: SocketAddr) -> BridgeConfig {
    let mut cfg = BridgeConfig::new(ACCOUNT_SID, TWILIO_TOKEN, OPENAI_KEY);
    cfg.twilio_api_base = format!("http://{cloud}");
    cfg.openai_api_base = format!("http://{cloud}");
    cfg.reconnect = ReconnectConfig {
        base_backoff_ms: 10,
        max_backoff_ms: 20,
        max_attempts: 3,
        ..ReconnectConfig::default()
    };
    cfg
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "child fixture, run by a_short_pause_preserves_the_call_and_its_model_connection"]
fn paused_voice_subject() {
    use crate::paused_process::{input, report};
    let cloud = input().parse().unwrap();
    let telemetry = Arc::new(MemorySink::default());
    let bridge = Arc::new(TwilioRealtimeBridge::new(
        bridge_config(cloud),
        Arc::clone(&telemetry) as _,
    ));
    let (host, sense, _audio) = start_sense(bridge, Arc::clone(&telemetry));
    report(sense.local_addr().unwrap());
    assert_eq!(input(), "reply");
    assert!(host.push(
        method::OUTBOUND,
        &outbound(&host, "CA-PAUSE", "pause-reply", "Still here."),
        Some(1)
    ));
    assert_eq!(
        recv_response(&host, 1, WAIT).unwrap()["external_message_id"],
        "resp:pause-reply"
    );
    report("reply");
    assert_eq!(input(), "closed");
    assert!(wait_until(WAIT, || {
        sense.handler().active_calls() == 0
            && telemetry
                .events()
                .iter()
                .any(|e| e.name == "call_ended" && e.attrs["reason"] == "stream_closed")
    }));
    report("closed");
    assert_eq!(input(), "quit");
    sense.stop();
}

#[cfg(target_os = "linux")]
#[test]
fn a_short_pause_preserves_the_call_and_its_model_connection() {
    use crate::paused_process::Subject;
    let (cloud, addr) = FakeCloud::start();
    let mut subject = Subject::start("media_plane::paused_voice_subject", &addr.to_string());
    let listen = subject.receive().parse().unwrap();
    let mut caller = dial_in(listen, "CA-PAUSE");
    assert!(wait_until(WAIT, || cloud.sessions.load(Ordering::SeqCst) == 1));
    for paused in [false, true] {
        // A quiet read is more likely to be interrupted than one carrying audio continuously.
        // Twelve 5 ms pauses exercise both independently scheduled polling loops (#5441).
        for _ in 0..12 {
            std::thread::sleep(Duration::from_millis(20));
            if paused {
                subject.pause();
            }
            let before = cloud.frames_of("input_audio_buffer.append").len();
            caller.send(&json!({"event": "media", "streamSid": "MZ1",
                "media": {"payload": STANDARD.encode([0xff; 160])}}));
            assert!(
                wait_until(WAIT, || cloud.frames_of("input_audio_buffer.append").len()
                    > before),
                "caller audio stopped reaching the model (paused={paused})"
            );
            assert_eq!(
                cloud.sessions.load(Ordering::SeqCst),
                1,
                "model reconnected"
            );
            assert_eq!(cloud.closed_sessions.load(Ordering::SeqCst), 0);
        }
    }
    subject.send("reply");
    assert!(caller.hear_until(|h| heard_mark(h, "resp:pause-reply")));
    assert_eq!(
        of_event(&caller.heard, "media")[0]["media"]["payload"],
        reply_audio(1)
    );
    assert_eq!(subject.receive(), "reply");
    assert_eq!(cloud.sessions.load(Ordering::SeqCst), 1);
    assert_eq!(cloud.closed_sessions.load(Ordering::SeqCst), 0);
    caller.ws.close(None).unwrap();
    let _ = caller.ws.flush();
    subject.send("closed");
    assert_eq!(subject.receive(), "closed");
    assert!(wait_until(WAIT, || cloud
        .closed_sessions
        .load(Ordering::SeqCst)
        == 1));
    subject.finish();
}

fn start_sense(
    control: Arc<dyn CallControlSink>,
    telemetry: Arc<MemorySink>,
) -> (MockHost, VoiceSense, tempfile::TempDir) {
    start_sense_at(
        control,
        telemetry,
        TcpListener::bind("127.0.0.1:0").unwrap(),
        BASE_URL,
    )
}

fn start_sense_at(
    control: Arc<dyn CallControlSink>,
    telemetry: Arc<MemorySink>,
    listener: TcpListener,
    public_base_url: &str,
) -> (MockHost, VoiceSense, tempfile::TempDir) {
    let audio = tempfile::tempdir().unwrap();
    let cfg = VoiceConfig::new(
        "assistant",
        &listener.local_addr().unwrap().to_string(),
        public_base_url,
        TWILIO_TOKEN,
        audio.path().to_path_buf(),
    );
    let (host, connector) = MockHost::new("tok-voice", Limits::default(), true);
    let sense = VoiceSense::start_on(
        listener,
        cfg,
        "tok-voice",
        Arc::new(connector),
        control,
        telemetry,
    )
    .unwrap();
    assert!(sense.client().wait_connected(WAIT));
    (host, sense, audio)
}

fn webhook(listen: SocketAddr, endpoint: &str, params: &[(&str, &str)]) -> String {
    webhook_at(listen, BASE_URL, endpoint, params)
}

fn webhook_at(
    listen: SocketAddr,
    public_base_url: &str,
    endpoint: &str,
    params: &[(&str, &str)],
) -> String {
    let params: BTreeMap<String, String> = params
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let sig = compute_twilio_signature(
        TWILIO_TOKEN,
        &format!("{public_base_url}{endpoint}"),
        &params,
    );
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(&params)
        .finish();
    ureq::post(&format!("http://{listen}{endpoint}"))
        .set("X-Twilio-Signature", &sig)
        .set("Content-Type", "application/x-www-form-urlencoded")
        .send_string(&body)
        .unwrap()
        .into_string()
        .unwrap()
}

fn stream_at(listen: SocketAddr, public_base_url: &str, call_sid: &str, twiml: &str) -> TwilioPeer {
    let websocket_base = public_base_url
        .replace("https://", "wss://")
        .replace("http://", "ws://");
    assert!(
        twiml.contains(&format!("<Stream url=\"{websocket_base}/media-stream\"")),
        "{twiml}"
    );
    let mut peer = TwilioPeer::connect(listen);
    peer.send(&json!({"event": "start", "start": {
        "callSid": call_sid, "streamSid": "MZ1",
        "customParameters": {"OuroToken": crate::support::twiml_token(twiml)}
    }}));
    peer
}

/// Dials in: the signed `/incoming` webhook, then `/media-stream` with the TwiML's token.
fn dial_in(listen: SocketAddr, call_sid: &str) -> TwilioPeer {
    dial_in_at(listen, BASE_URL, call_sid)
}

fn dial_in_local(listen: SocketAddr, call_sid: &str) -> TwilioPeer {
    dial_in_at(listen, &format!("http://{listen}"), call_sid)
}

fn dial_in_at(listen: SocketAddr, public_base_url: &str, call_sid: &str) -> TwilioPeer {
    let twiml = webhook_at(
        listen,
        public_base_url,
        "/incoming",
        &[
            ("CallSid", call_sid),
            ("From", "+15550101"),
            ("To", "+15550199"),
        ],
    );
    stream_at(listen, public_base_url, call_sid, &twiml)
}

fn outbound(host: &MockHost, call_id: &str, key: &str, text: &str) -> OutboundParams {
    OutboundParams {
        meta: host.meta(),
        idempotency_key: key.into(),
        transport: "voice_pstn".into(),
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

/// Runs a call-control action, granting it when the host must authorize it.
fn act(host: &MockHost, request_id: &str, name: ActionName, args: Value) -> Value {
    let req = ActionRequest {
        meta: host.meta(),
        request_id: request_id.into(),
        action: name,
        args,
        deadline: now_ms() + 60_000,
    };
    let digest = req.digest();
    assert!(host.push(method::ACTION_REQUEST, &req, None));
    if name.needs_authorization() {
        assert!(host.push(
            method::ACTION_AUTHORIZE,
            &ActionAuthorize {
                meta: host.meta(),
                request_id: request_id.into(),
                decision: Decision::Granted,
                approval_digest: Some(digest),
                expires_at: now_ms() + 60_000,
            },
            None,
        ));
    }
    let Some(Frame::Notification { params, .. }) = host.recv_method(method::ACTION_RESULT, WAIT)
    else {
        panic!("no result for {request_id}");
    };
    params
}

fn inbound_text(host: &MockHost) -> String {
    let Some(Frame::Request { params, .. }) = host.recv_method(method::INBOUND, WAIT) else {
        panic!("no inbound");
    };
    params["content_blocks"][0]["text"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn a_number_connected_without_a_fallback_gets_one_and_the_owners_stays() {
    let (cloud, addr) = FakeCloud::start();
    let answer = format!("{BASE_URL}/incoming");
    let number = |sid: &str, set: Value| {
        let mut number = json!({"sid": sid, "voice_url": answer, "voice_fallback_url": "",
            "voice_application_sid": "", "trunk_sid": null});
        for (key, value) in set.as_object().unwrap() {
            number[key] = value.clone();
        }
        number
    };
    *cloud.numbers.lock().unwrap() = Some(json!({"incoming_phone_numbers": [
        number("PNempty", json!({})),
        number("PNnull", json!({"voice_fallback_url": null, "voice_application_sid": null})),
        number("PNowners", json!({"voice_fallback_url": "https://owner.example.test/oops"})),
        number("PNanother", json!({"voice_url": "https://other.example.test/incoming"})),
        number("PNapp", json!({"voice_application_sid": "AP1"})),
        number("PNtrunk", json!({"trunk_sid": "TK1"})),
    ]}));
    assert_eq!(set_fallbacks(&bridge_config(addr), &answer), Ok(2));
    let form = BTreeMap::from([("VoiceFallbackUrl".into(), FALLBACK_URL.trim().into())]);
    let set = |sid| {
        let path = format!("/2010-04-01/Accounts/{ACCOUNT_SID}/IncomingPhoneNumbers/{sid}.json");
        ("POST".to_string(), path, form.clone())
    };
    assert_eq!(*cloud.rest.lock().unwrap(), [set("PNempty"), set("PNnull")]);

    let closed = RefusingAddress::hold();
    let mut offline = bridge_config(addr);
    offline.twilio_api_base = format!("http://{}", closed.addr());
    let why = set_fallbacks(&offline, &answer).unwrap_err();
    assert!(why.is_retryable(), "{why:?}");
}

/// The page sends back the TwiML in its own address.
#[test]
fn the_fallback_says_what_the_sense_says_when_it_cannot_talk() {
    let (page, query) = FALLBACK_URL.trim().split_once('?').unwrap();
    assert_eq!(page, "https://twimlets.com/echo");
    let says = parse_form_urlencoded(query.as_bytes())["Twiml"].replace('\'', "&apos;");
    assert!(stream_failure_twiml().ends_with(&says), "{says}");
}

#[test]
fn credentials_are_checked_against_twilio_and_openai_before_the_sense_takes_calls() {
    let (_cloud, addr) = FakeCloud::start();
    assert_eq!(verify_credentials(&bridge_config(addr)), Ok(()));

    let mut bad_key = bridge_config(addr);
    bad_key.openai_api_key = "sk-wrong".into();
    let Err(CredentialProblem::Rejected(why)) = verify_credentials(&bad_key) else {
        panic!("a wrong OpenAI key must be rejected");
    };
    assert!(why.starts_with("OpenAI rejected"), "{why}");
    assert!(why.contains("HTTP 401"), "{why}");

    let mut no_model = bridge_config(addr);
    no_model.realtime_model = "gpt-nope".into();
    let Err(CredentialProblem::Rejected(why)) = verify_credentials(&no_model) else {
        panic!("a model the key cannot use must be rejected");
    };
    assert!(
        why.contains("model gpt-nope") && why.contains("HTTP 404"),
        "{why}"
    );

    let mut no_speech = bridge_config(addr);
    no_speech.speech_model = Some("tts-nope".into());
    assert!(matches!(
        verify_credentials(&no_speech),
        Err(CredentialProblem::Rejected(why)) if why.contains("model tts-nope")
    ));

    let mut bad_token = bridge_config(addr);
    bad_token.twilio_auth_token = "wrong".into();
    let Err(CredentialProblem::Rejected(why)) = verify_credentials(&bad_token) else {
        panic!("a wrong Twilio token must be rejected");
    };
    assert!(why.starts_with("Twilio rejected"), "{why}");
    assert!(why.contains("auth token (HTTP 401)"), "{why}");

    let closed = RefusingAddress::hold();
    let mut offline = bridge_config(addr);
    offline.twilio_api_base = format!("http://{}", closed.addr());
    assert!(matches!(
        verify_credentials(&offline),
        Err(CredentialProblem::Unreachable(why)) if why.starts_with("could not reach Twilio")
    ));
}

#[test]
fn azure_is_checked_by_opening_a_session_and_asking_for_a_transcript_and_speech() {
    let (cloud, addr) = FakeCloud::start();
    let mut good = bridge_config(addr);
    good.on_azure(&format!("http://{addr}/"));
    good.realtime_model = "rt".into();
    good.transcription_model = "ears".into();
    assert_eq!(verify_credentials(&good), Ok(()));
    good.speech_model = Some("tts".into());
    assert_eq!(verify_credentials(&good), Ok(()));
    assert!(cloud.speech.lock().unwrap().is_empty(), "it cost nothing");

    let rejected = |change: fn(&mut BridgeConfig), says: &str| {
        let mut cfg = good.clone();
        change(&mut cfg);
        let Err(CredentialProblem::Rejected(why)) = verify_credentials(&cfg) else {
            panic!("must be rejected: {says}");
        };
        assert!(
            why.starts_with("Azure OpenAI rejected") && why.contains(says),
            "{why}"
        );
        assert!(!why.contains(&cfg.openai_api_key), "{why}");
    };
    rejected(
        |c| c.openai_api_key = "sk-wrong".into(),
        "the API key (HTTP 401)",
    );
    rejected(
        |c| c.realtime_model = "rt-nope".into(),
        "`rt-nope`, which is not a deployment",
    );
    rejected(
        |c| c.transcription_model = "ears-nope".into(),
        "`ears-nope`, which is not a deployment",
    );
    rejected(
        |c| c.speech_model = Some("tts-nope".into()),
        "`tts-nope`, which is not a deployment",
    );
    rejected(
        |c| c.speech_model = Some("rt".into()),
        "`rt`, which is not a deployment there that can do this",
    );
    rejected(
        |c| c.voice = "nosuch".into(),
        "`nosuch`, which is not a voice `tts` has",
    );

    cloud.refuse_sessions.store(true, Ordering::SeqCst);
    let Err(CredentialProblem::Unreachable(why)) = verify_credentials(&good) else {
        panic!("an outage is not a bad key");
    };
    assert!(why.starts_with("Azure OpenAI answered HTTP 503"), "{why}");
}

#[test]
fn a_sense_without_a_media_plane_says_what_is_wrong() {
    let missing = "missing the Twilio account SID: pass --twilio-account-sid";
    says_in_health(
        UnconfiguredCallControl::because(missing),
        "needs_config",
        missing,
    );
    let away = "cannot connect to azure.example.test: timed out";
    says_in_health(UnconfiguredCallControl::unreachable(away), "error", away);
}

fn says_in_health(control: UnconfiguredCallControl, status: &str, reason: &str) {
    let (_host, sense, _audio) = start_sense(Arc::new(control), Arc::new(MemorySink::default()));
    let listen = sense.local_addr().unwrap();
    let resp = match ureq::get(&format!("http://{listen}/health")).call() {
        Err(ureq::Error::Status(503, resp)) => resp,
        other => panic!("expected 503, got {other:?}"),
    };
    let health: Value = resp.into_json_value();
    assert_eq!(health["status"], status);
    assert_eq!(
        health["detail"],
        format!("{reason}: calls are refused, and speech and call control return unavailable")
    );
    assert!(wait_until(WAIT, || {
        sense
            .client()
            .health()
            .1
            .as_deref()
            .is_some_and(|d| d.starts_with(reason))
    }));
    sense.stop();
}

#[test]
fn a_call_is_heard_answered_interrupted_and_ended_through_twilio_and_realtime() {
    let (cloud, cloud_addr) = FakeCloud::start();
    let telemetry = Arc::new(MemorySink::default());
    let bridge = Arc::new(TwilioRealtimeBridge::new(
        bridge_config(cloud_addr),
        Arc::clone(&telemetry) as _,
    ));
    let (host, sense, _audio) = start_sense(bridge, Arc::clone(&telemetry));
    let listen = sense.local_addr().unwrap();

    // The sense declares realtime voice and its actions, and its health names the plane.
    let hello = host.handshakes.lock().unwrap().recv_timeout(WAIT).unwrap();
    assert!(hello.capabilities.voice_realtime);
    assert_eq!(hello.capabilities.actions, voice_action_capabilities());
    let health: Value = ureq::get(&format!("http://{listen}/health"))
        .call()
        .unwrap()
        .into_json_value();
    assert_eq!(health["ok"], true);
    assert_eq!(health["status"], "ready");
    assert_eq!(health["media_actuator"], MEDIA_ACTUATOR);

    // A caller dials in. The host hears the call connect, and the model session is set up for
    // phone audio in Slugger's voice.
    let mut caller = dial_in(listen, "CA1");
    assert_eq!(inbound_text(&host), "[call connected]");
    assert!(wait_until(WAIT, || !cloud
        .frames_of("session.update")
        .is_empty()));
    let session = &cloud.frames_of("session.update")[0]["session"];
    assert_eq!(session["audio"]["output"]["voice"], "cedar");
    assert_eq!(session["audio"]["input"]["format"]["type"], "audio/pcmu");
    assert_eq!(session["audio"]["output"]["format"]["type"], "audio/pcmu");
    assert_eq!(
        session["audio"]["input"]["turn_detection"]["create_response"],
        false
    );

    // The caller's audio reaches the model byte for byte, in order.
    let question = voiced_frames(5, 2_000.0);
    for frame in &question {
        caller.media(frame);
    }
    assert!(wait_until(WAIT, || cloud
        .frames_of("input_audio_buffer.append")
        .len()
        == 5));
    assert_eq!(cloud.heard(), a_moment_later(&question));

    // The model's transcript reaches the host as the caller's words.
    cloud.push(json!({
        "type": "conversation.item.input_audio_transcription.completed",
        "item_id": "item-1", "transcript": "What time do you open?"
    }));
    assert_eq!(inbound_text(&host), "What time do you open?");

    // The host requests its exact line, and the caller gets the model's audio followed by a
    // mark named for the reply.
    assert!(host.push(
        method::OUTBOUND,
        &outbound(&host, "CA1", "speak-1", "We open at nine."),
        Some(1)
    ));
    assert_eq!(
        recv_response(&host, 1, WAIT).unwrap()["external_message_id"],
        "resp:speak-1"
    );
    assert!(wait_until(WAIT, || !cloud
        .frames_of("response.create")
        .is_empty()));
    let create = &cloud.frames_of("response.create")[0];
    assert_eq!(create["response"]["conversation"], "none");
    assert_eq!(
        create["response"]["metadata"]["ouro_response_id"],
        "resp:speak-1"
    );
    assert!(
        create["response"]["instructions"]
            .as_str()
            .unwrap()
            .ends_with("We open at nine.")
    );
    assert!(caller.hear_until(|h| heard_mark(h, "resp:speak-1")));
    let media = of_event(&caller.heard, "media");
    assert_eq!(media.len(), 1);
    assert_eq!(media[0]["media"]["payload"], reply_audio(1));
    assert_eq!(media[0]["streamSid"], "MZ1");

    // Until Twilio says the caller heard it all, the floor is the reply's.
    assert!(host.push(
        method::OUTBOUND,
        &outbound(&host, "CA1", "speak-2", "Anything else?"),
        Some(2)
    ));
    let held = recv_response(&host, 2, WAIT).unwrap_err();
    assert_eq!(held.code, code::RETRYABLE);
    assert!(
        held.message.contains("assistant_has_floor"),
        "{}",
        held.message
    );
    caller.acknowledge_mark(&host);

    // The next reply plays, and the caller talks over it: the reply stops on the caller's line
    // (`clear`) and in the model (`response.cancel`), and the host hears the barge-in. Audio
    // the model still sends for the cancelled reply never reaches the caller.
    cloud.hold_next_reply.store(true, Ordering::SeqCst);
    assert!(host.push(
        method::OUTBOUND,
        &outbound(&host, "CA1", "speak-2", "Anything else?"),
        Some(3)
    ));
    assert!(recv_response(&host, 3, WAIT).is_ok());
    let heard_before = caller.heard.len();
    assert!(caller.hear_until(|h| of_event(&h[heard_before..], "media").len() == 1));
    cloud.push(json!({"type": "input_audio_buffer.speech_started", "item_id": "item-1b"}));
    assert!(caller.hear_until(|h| !of_event(h, "clear").is_empty()));
    assert_eq!(of_event(&caller.heard, "clear")[0]["streamSid"], "MZ1");
    assert!(wait_until(WAIT, || !cloud
        .frames_of("response.cancel")
        .is_empty()));
    assert_eq!(cloud.frames_of("response.cancel")[0]["response_id"], "rt-2");
    let Some(Frame::Notification { params, .. }) = host.recv_method(method::BARGE_IN, WAIT) else {
        panic!("the host must hear the barge-in");
    };
    assert_eq!(params["call_id"], "CA1");
    cloud.push(
        json!({"type": "response.output_audio.delta", "response_id": "rt-2",
        "delta": reply_audio(99)}),
    );
    cloud.push(json!({"type": "response.done", "response": {"id": "rt-2", "status": "cancelled"}}));
    let after_clear = caller.heard.len();
    caller.media(&[0xff; 160]);
    caller.hear_within(Duration::from_millis(200), |_| false);
    assert!(
        caller.heard[after_clear..]
            .iter()
            .all(|f| f["media"]["payload"] != reply_audio(99) && f["event"] != "mark"),
        "{:?}",
        &caller.heard[after_clear..]
    );

    cloud.push(json!({
        "type": "conversation.item.input_audio_transcription.completed",
        "item_id": "item-1b", "transcript": "Can I book a table?"
    }));
    assert_eq!(inbound_text(&host), "Can I book a table?");

    // They talk over the next reply too, and it stops just the same: its own `clear`, its own
    // `response.cancel`, its own barge-in, and nothing of it afterwards.
    cloud.hold_next_reply.store(true, Ordering::SeqCst);
    assert!(host.push(
        method::OUTBOUND,
        &outbound(&host, "CA1", "speak-2b", "For how many?"),
        Some(5)
    ));
    assert!(recv_response(&host, 5, WAIT).is_ok());
    assert!(
        caller.hear_until(|h| of_event(h, "media")
            .iter()
            .any(|f| f["media"]["payload"] == reply_audio(3))),
        "the second reply must be playing before they talk over it"
    );
    let heard_before = caller.heard.len();
    cloud.push(json!({"type": "input_audio_buffer.speech_started", "item_id": "item-2"}));
    assert!(
        caller.hear_until(|h| !of_event(&h[heard_before..], "clear").is_empty()),
        "the second reply was not stopped: {:?}",
        telemetry.names()
    );
    assert!(wait_until(WAIT, || cloud
        .frames_of("response.cancel")
        .len()
        == 2));
    assert_eq!(cloud.frames_of("response.cancel")[1]["response_id"], "rt-3");
    let Some(Frame::Notification { params, .. }) = host.recv_method(method::BARGE_IN, WAIT) else {
        panic!("the host must hear the second barge-in");
    };
    assert_eq!(params["call_id"], "CA1");
    let after_clear = caller.heard.len();
    cloud.push(
        json!({"type": "response.output_audio.delta", "response_id": "rt-3",
        "delta": reply_audio(98)}),
    );
    cloud.push(json!({"type": "response.done", "response": {"id": "rt-3", "status": "cancelled"}}));
    cloud.push(json!({
        "type": "conversation.item.input_audio_transcription.completed",
        "item_id": "item-2", "transcript": "For two."
    }));
    assert_eq!(inbound_text(&host), "For two.");
    caller.hear_within(Duration::from_millis(200), |_| false);
    assert_eq!(caller.heard[after_clear..], [] as [Value; 0]);

    // A reply the model refuses gets a mark at once, so it never holds the floor.
    cloud.refuse_next_reply.store(true, Ordering::SeqCst);
    assert!(host.push(
        method::OUTBOUND,
        &outbound(&host, "CA1", "speak-3", "Let me check."),
        Some(4)
    ));
    assert_eq!(
        recv_response(&host, 4, WAIT).unwrap()["external_message_id"],
        "resp:speak-3"
    );
    // A refusal has no audio. End the read budget on its first frame, just as if the
    // deadline passed between reading the mark and checking what the caller heard.
    let before_refusal = caller.heard.len();
    let deadline = Instant::now() + WAIT;
    let marked = caller.hear_while(
        |h| h.len() == before_refusal && Instant::now() < deadline,
        |h| heard_mark(&h[before_refusal..], "cut:resp:speak-3"),
    );
    assert!(
        cloud
            .frames_of("response.create")
            .iter()
            .any(|f| f["event_id"] == "resp:speak-3"),
        "the model never received resp:speak-3"
    );
    assert!(
        telemetry.events().iter().any(|e| e.name == "model_error"
            && e.attrs["call_id"] == "CA1"
            && e.attrs["detail"] == "refused"),
        "the bridge never reported the refusal: {:?}",
        telemetry.names()
    );
    assert!(
        marked,
        "expected the refusal mark for resp:speak-3, heard {:?}",
        &caller.heard[before_refusal..]
    );
    caller.acknowledge_mark(&host);
    assert!(host.push(
        method::OUTBOUND,
        &outbound(&host, "CA1", "speak-4", "What day?"),
        Some(6)
    ));
    assert_eq!(
        recv_response(&host, 6, WAIT).unwrap()["external_message_id"],
        "resp:speak-4"
    );
    let heard_before = caller.heard.len();
    assert!(caller.hear_until(|h| heard_mark(&h[heard_before..], "resp:speak-4")));
    assert_eq!(
        of_event(&caller.heard[heard_before..], "media")[0]["media"]["payload"],
        reply_audio(4)
    );

    // DTMF plays as keypad tones on the caller's line.
    let heard_before = caller.heard.len();
    let result = act(
        &host,
        "dtmf-1",
        ActionName::VoiceSendDtmf,
        json!({"call_id": "CA1", "digits": "1"}),
    );
    assert_eq!(result["status"], "ok");
    let tones = dtmf_mulaw("1");
    let frames = tones.len() / 160;
    assert!(caller.hear_until(|h| of_event(&h[heard_before..], "media").len() == frames));
    let played: Vec<u8> = of_event(&caller.heard[heard_before..], "media")
        .iter()
        .flat_map(|f| {
            STANDARD
                .decode(f["media"]["payload"].as_str().unwrap())
                .unwrap()
        })
        .collect();
    assert_eq!(played, tones);

    // A warm transfer is refused plainly; a cold one goes to Twilio as a <Dial>.
    let warm = act(
        &host,
        "pass-warm",
        ActionName::VoicePass,
        json!({"call_id": "CA1", "target": "+15550155", "warm_transfer": true}),
    );
    assert_eq!(warm["status"], "error");
    assert_eq!(warm["error"]["code"], code::UNSUPPORTED);
    assert!(
        warm["error"]["message"]
            .as_str()
            .unwrap()
            .contains("warm_transfer=false")
    );
    let cold = act(
        &host,
        "pass-cold",
        ActionName::VoicePass,
        json!({"call_id": "CA1", "target": "+15550155"}),
    );
    assert_eq!(cold["status"], "ok");
    let (verb, path, form) = cloud.rest_calls().pop().unwrap();
    assert_eq!(verb, "POST");
    assert_eq!(
        path,
        format!("/2010-04-01/Accounts/{ACCOUNT_SID}/Calls/CA1.json")
    );
    assert!(form["Twiml"].contains("<Dial>+15550155</Dial>"), "{form:?}");

    // Hanging up goes to Twilio once the caller has heard the last words, then Twilio stops the
    // stream and the model session closes.
    let rest_calls = cloud.rest_calls().len();
    let heard_before = caller.heard.len();
    caller.send(&json!({"event": "mark", "mark": {"name": "resp:speak-4"}}));
    let end = std::thread::scope(|scope| {
        let end = scope.spawn(|| {
            act(
                &host,
                "end-1",
                ActionName::VoiceEndCall,
                json!({"call_id": "CA1", "last_words": "Bye!", "reason": "caller_done"}),
            )
        });
        assert!(caller.hear_until(|h| !of_event(&h[heard_before..], "mark").is_empty()));
        assert_eq!(cloud.rest_calls().len(), rest_calls);
        let heard = caller.heard.last().unwrap().clone();
        caller.send(&heard);
        end.join().unwrap()
    });
    assert_eq!(end["status"], "ok");
    let (_, path, form) = cloud.rest_calls().pop().unwrap();
    assert_eq!(
        path,
        format!("/2010-04-01/Accounts/{ACCOUNT_SID}/Calls/CA1.json")
    );
    assert_eq!(form["Status"], "completed");
    caller.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    assert!(caller.closed());
    assert!(wait_until(WAIT, || cloud
        .closed_sessions
        .load(Ordering::SeqCst)
        == 1));
    assert_eq!(sense.handler().active_calls(), 0);
    let mut ends = telemetry.events();
    ends.retain(|e| e.name == "call_ended");
    assert_eq!(ends.len(), 1, "one call ends once");
    assert_eq!(ends[0].attrs["reason"], "caller_done");

    // Twilio asks what to do next only when the stream closed with the caller still on the
    // line, which means the sense lost the call: the caller hears why, then the line drops.
    let ended: BTreeMap<String, String> = [("CallSid", "CA1"), ("CallStatus", "in-progress")]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let sig = compute_twilio_signature(TWILIO_TOKEN, &format!("{BASE_URL}/stream-ended"), &ended);
    let twiml = ureq::post(&format!("http://{listen}/stream-ended"))
        .set("X-Twilio-Signature", &sig)
        .send_string("CallSid=CA1&CallStatus=in-progress")
        .unwrap()
        .into_string()
        .unwrap();
    assert!(
        twiml.contains("<Say>Sorry, I can&apos;t talk right now"),
        "{twiml}"
    );

    sense.stop();
}

#[test]
fn the_voice_reports_an_extra_word_without_replaying_or_logging_the_line() {
    let (cloud, addr) = FakeCloud::start();
    let telemetry = Arc::new(MemorySink::default());
    let mut cfg = bridge_config(addr);
    cfg.on_azure(&format!("http://{addr}"));
    cfg.realtime_model = "rt".into();
    let bridge = Arc::new(TwilioRealtimeBridge::new(cfg, Arc::clone(&telemetry) as _));
    let (host, sense, _audio) = start_sense(bridge, Arc::clone(&telemetry));
    let mut caller = dial_in(sense.local_addr().unwrap(), "CA-READ");
    assert_eq!(inbound_text(&host), "[call connected]");

    let say = |caller: &mut TwilioPeer, n: usize, key: &str, line: &str| {
        cloud.hold_next_reply.store(true, Ordering::SeqCst);
        let reply = outbound(&host, "CA-READ", key, line);
        assert!(host.push(method::OUTBOUND, &reply, Some(n as u64)));
        let receipt = recv_response(&host, n as u64, WAIT).unwrap();
        assert_eq!(receipt["external_message_id"], format!("resp:{key}"));
        // The first media frame must not wait for either the transcript or response.done.
        assert!(caller.hear_until(|h| of_event(h, "media").len() == n));
        assert_eq!(
            caller.heard.last().unwrap()["media"]["payload"],
            reply_audio(n)
        );
        let requests = cloud.frames_of("response.create");
        assert_eq!(requests.len(), n);
        let request = &requests[n - 1]["response"];
        assert_eq!(
            request["metadata"]["ouro_response_id"],
            receipt["external_message_id"]
        );
        assert_eq!(request["conversation"], "none");
        assert_eq!(request["input"], json!([]));
        let instructions = request["instructions"].as_str().unwrap();
        assert!(!instructions.contains("Understood"));
        assert_eq!(instructions.split_once("\n\n").unwrap().1, line);
    };
    let reports = || {
        telemetry
            .events()
            .into_iter()
            .filter(|e| e.name == "reply_transcript")
            .collect::<Vec<_>>()
    };

    let line = "Before I go, the blue clock runs slow.";
    say(&mut caller, 1, "extra", line);
    cloud.push(
        json!({"type": "response.output_audio_transcript.done", "response_id": "rt-1",
        "output_index": 0, "content_index": 0, "transcript": format!("Understood. {line}")}),
    );
    cloud.push(json!({"type": "response.done", "response": {
        "id": "rt-1", "status": "completed", "output": [{"type": "message", "role": "assistant",
            "content": [{"type": "output_audio", "transcript": format!("Understood. {line}")}]}]
    }}));
    assert!(caller.hear_until(|h| heard_mark(h, "resp:extra")));
    caller.acknowledge_mark(&host);
    assert!(wait_until(WAIT, || !reports().is_empty()));
    let events = reports();
    assert_eq!(events.len(), 1, "the voice reported an extra word");
    assert_eq!(events[0].level, ouro_sense_sdk::telemetry::Level::Warn);
    assert_eq!(
        json!(events[0].attrs),
        json!({
            "call_id": "CA-READ", "response_id": "resp:extra", "result": "mismatch",
            "expected_words": 8, "reported_words": 9
        })
    );

    // A final transcript can arrive before the caller interrupts. Even a late "completed"
    // must not count the partial line, mark it as played, or attach it to the next reply.
    say(&mut caller, 2, "stopped", "One moment please.");
    cloud.push(
        json!({"type": "response.output_audio_transcript.done", "response_id": "rt-2",
        "output_index": 0, "content_index": 0, "transcript": "One"}),
    );
    cloud.push(json!({"type": "input_audio_buffer.speech_started", "item_id": "interrupt"}));
    assert!(caller.hear_until(|h| !of_event(h, "clear").is_empty()));
    assert!(host.recv_method(method::BARGE_IN, WAIT).is_some());
    assert!(wait_until(WAIT, || !cloud
        .frames_of("response.cancel")
        .is_empty()));
    assert_eq!(cloud.frames_of("response.cancel")[0]["response_id"], "rt-2");
    cloud.push(
        json!({"type": "conversation.item.input_audio_transcription.completed",
        "item_id": "interrupt", "transcript": "Go on."}),
    );
    assert_eq!(inbound_text(&host), "Go on.");
    say(&mut caller, 3, "next", "Here's the time.");
    cloud.push(json!({"type": "response.done", "response": {"id": "rt-2", "status": "completed"}}));
    cloud.push(
        json!({"type": "response.audio_transcript.done", "response_id": "rt-3",
        "output_index": 0, "content_index": 0, "transcript": "  HERE’S the time!"}),
    );
    cloud.push(json!({"type": "response.done", "response": {"id": "rt-3", "status": "completed"}}));
    assert!(caller.hear_until(|h| heard_mark(h, "resp:next")));
    caller.acknowledge_mark(&host);
    assert!(!heard_mark(&caller.heard, "resp:stopped"));
    assert!(wait_until(WAIT, || reports().len() >= 2));
    let events = reports();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].attrs["response_id"], "resp:next");
    assert_eq!(events[1].attrs["result"], "match");
    assert_eq!(events[1].attrs["reported_words"], 3);
    assert_eq!(cloud.frames_of("response.create").len(), 3);
    assert_eq!(of_event(&caller.heard, "media").len(), 3);
    let logged = serde_json::to_string(&telemetry.events())
        .unwrap()
        .to_lowercase();
    for private in ["understood", "clock", "moment", "here’s", "here's"] {
        assert!(!logged.contains(private), "speech leaked into telemetry");
    }
    sense.stop();
}

#[test]
fn a_speech_model_reads_each_reply_and_the_realtime_model_is_never_asked_to() {
    speech_model_readback(false, false);
}

fn speech_model_readback(wait_for_stop_before_receipt: bool, retry_before_stop: bool) {
    let (cloud, addr) = FakeCloud::start();
    let telemetry = Arc::new(MemorySink::default());
    let mut cfg = bridge_config(addr);
    cfg.on_azure(&format!("http://{addr}"));
    cfg.realtime_model = "rt".into();
    cfg.speech_model = Some("tts".into());
    let bridge = Arc::new(TwilioRealtimeBridge::new(cfg, Arc::clone(&telemetry) as _));
    let (host, sense, _audio) = start_sense(bridge, Arc::clone(&telemetry));
    let mut caller = dial_in(sense.local_addr().unwrap(), "CA-TTS");
    assert_eq!(inbound_text(&host), "[call connected]");
    let whole = spoken().len() / 2 / 3;
    let send = |n: u64, key: &str, line: &str, answers: Vec<Said>| {
        cloud.speech_answers.lock().unwrap().extend(answers);
        let reply = outbound(&host, "CA-TTS", key, line);
        assert!(host.push(method::OUTBOUND, &reply, Some(n)));
    };
    let say = |n: u64, key: &str, line: &str, answers: Vec<Said>| {
        send(n, key, line, answers);
        assert!(recv_response(&host, n, WAIT).is_ok());
    };
    let asked = || cloud.speech.lock().unwrap().len();
    let logged = |name: &str| {
        let events = telemetry.events();
        events.into_iter().filter(|e| e.name == name).count()
    };

    // The speech model gets the words alone, and the caller hears all it says.
    let question = "Can you tell me which bus goes to the market?";
    say(1, "bus", question, vec![]);
    assert!(caller.hear_until(|h| heard_mark(h, "resp:bus")));
    assert_eq!(
        *cloud.speech.lock().unwrap(),
        [json!({"model": "tts", "voice": "cedar", "input": question, "response_format": "pcm"})]
    );
    assert_eq!(played(&caller.heard), whole);
    caller.acknowledge_mark(&host);
    assert!(wait_until(WAIT, || logged("reply_read") == 1));

    // A caller who talks over it hears no more of it, and it isn't marked as heard.
    let (go_on, rest) = mpsc::channel();
    say(2, "stopped", "One moment.", vec![Said::Halfway(rest)]);
    assert!(caller.hear_until(|h| played(h) > whole));
    cloud.push(json!({"type": "input_audio_buffer.speech_started", "item_id": "interrupt"}));
    assert!(caller.hear_until(|h| !of_event(h, "clear").is_empty()));
    assert!(host.recv_method(method::BARGE_IN, WAIT).is_some());
    go_on.send(()).unwrap();
    cloud.push(
        json!({"type": "conversation.item.input_audio_transcription.completed",
        "item_id": "interrupt", "transcript": "Go on."}),
    );
    assert_eq!(inbound_text(&host), "Go on.");
    caller.heard.clear();
    // A failure before any sound costs the caller nothing but the wait, long enough for a model
    // that is down to come back.
    let failed = Instant::now();
    say(3, "again", "Here's the time.", vec![Said::Outage]);
    assert!(caller.hear_until(|h| heard_mark(h, "resp:again")));
    assert!(failed.elapsed() >= Duration::from_secs(1));
    assert_eq!(played(&caller.heard), whole, "only the new reply played");
    assert!(!heard_mark(&caller.heard, "resp:stopped"));
    caller.acknowledge_mark(&host);
    assert_eq!(asked(), 4);

    // The model that listens can drop without cutting off the one that speaks.
    caller.heard.clear();
    let (go_on, rest) = mpsc::channel();
    say(4, "through", "Nearly there.", vec![Said::Halfway(rest)]);
    assert!(caller.hear_until(|h| played(h) > 0));
    cloud.drop_now.store(true, Ordering::SeqCst);
    assert!(wait_until(WAIT, || logged("model_link_restored") == 1));
    go_on.send(()).unwrap();
    assert!(caller.hear_until(|h| heard_mark(h, "resp:through")));
    assert_eq!(played(&caller.heard), whole);
    caller.acknowledge_mark(&host);

    // A reply that can't be finished ends there and frees the floor. It never starts over once
    // the caller has heard some of it, and the Realtime model never says it instead.
    let before = asked();
    say(5, "broken", "Half past four.", vec![Said::BrokenOff]);
    assert!(caller.hear_until(|h| heard_mark(h, "cut:resp:broken")));
    assert_eq!(asked(), before + 1);
    caller.acknowledge_mark(&host);
    say(
        6,
        "mute",
        "Goodbye.",
        vec![Said::NoSound, Said::Outage, Said::Silence],
    );
    assert!(caller.hear_until(|h| heard_mark(h, "cut:resp:mute")));
    assert_eq!(asked(), before + 4);
    assert!(wait_until(WAIT, || logged("reply_not_completed") == 2));
    caller.acknowledge_mark(&host);

    // The key never follows a redirect to another host.
    let elsewhere = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    elsewhere.set_nonblocking(true).unwrap();
    let url = format!("http://{}/", elsewhere.local_addr().unwrap());
    let away = std::iter::repeat_with(|| Said::Elsewhere(url.clone()));
    say(7, "away", "See you soon.", away.take(3).collect());
    assert!(caller.hear_until(|h| heard_mark(h, "cut:resp:away")));
    assert!(elsewhere.accept().is_err());
    caller.acknowledge_mark(&host);

    // Once the caller talks over a reply, its words aren't sent again.
    let before = asked();
    let (arrived, arrivals) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    *cloud.held_speech.lock().unwrap() = Some(HeldSpeech {
        arrived,
        release: paused,
    });
    let mut releases = Vec::new();
    {
        let mut answers = cloud.speech_answers.lock().unwrap();
        if retry_before_stop {
            answers.push_back(Said::Outage);
        }
        // The bridge makes at most three attempts before giving up on a sentence.
        for _ in 0..3 {
            let (go_on, rest) = mpsc::channel();
            releases.push(go_on);
            answers.push_back(Said::LateOutage(rest));
        }
    }
    let reply = outbound(&host, "CA-TTS", "dropped", "One more thing.");
    assert!(host.push(method::OUTBOUND, &reply, Some(8)));
    // Keep every attempt unanswered until the interruption, even if a retry starts first.
    arrivals.recv_timeout(WAIT).unwrap();
    if !wait_for_stop_before_receipt {
        resume.send(()).unwrap();
    }
    if retry_before_stop {
        assert!(wait_until(WAIT, || asked() == before + 2));
    }
    cloud.push(json!({"type": "input_audio_buffer.speech_started", "item_id": "again"}));
    if wait_for_stop_before_receipt {
        assert!(wait_until(WAIT, || telemetry.events().iter().any(|e| {
            e.name == "reply_stopped" && e.attrs["response_id"] == "resp:dropped"
        })));
    }
    // Unlike the support helper, this keeps a barge-in that precedes the receipt.
    assert!(host.recv_response(8, WAIT).unwrap().is_ok());
    assert!(host.recv_method(method::BARGE_IN, WAIT).is_some());
    let stopped_at = asked();
    assert!(stopped_at > before);
    assert!(
        cloud.speech.lock().unwrap()[before..stopped_at]
            .iter()
            .all(|request| request["input"] == "One more thing.")
    );
    cloud.speech_answers.lock().unwrap().clear();
    for go_on in releases {
        let _ = go_on.send(());
    }
    cloud.push(
        json!({"type": "conversation.item.input_audio_transcription.completed",
        "item_id": "again", "transcript": "Yes?"}),
    );
    assert_eq!(inbound_text(&host), "Yes?");

    // A reply that only trickles in ends too, so the call isn't left silent.
    // The stopped worker already owns its answer. Leave the next answer unheld so a late
    // receipt cannot make the fixture cause a pre-audio timeout and another speech request.
    let heard_before = played(&caller.heard);
    send(9, "trickle", "Nearly done.", vec![Said::Trickle]);
    if wait_for_stop_before_receipt {
        assert!(caller.hear_until(|h| played(h) > heard_before));
        assert_eq!(asked(), stopped_at + 1);
        resume.send(()).unwrap();
    }
    assert!(recv_response(&host, 9, WAIT).is_ok());
    assert!(caller.hear_within(WAIT, |h| heard_mark(h, "cut:resp:trickle")));
    assert_eq!(asked(), stopped_at + 1);
    assert_eq!(
        cloud.speech.lock().unwrap()[stopped_at]["input"],
        "Nearly done."
    );
    assert!(!heard_mark(&caller.heard, "resp:dropped"));
    caller.acknowledge_mark(&host);

    // A longer reply is asked for a sentence at a time, and is one reply to the caller. One that
    // comes back silent is asked for again, and the caller doesn't sit through the silence.
    let since = |n: usize| -> Vec<Value> {
        let asked = cloud.speech.lock().unwrap();
        asked[n..].iter().map(|a| a["input"].clone()).collect()
    };
    caller.heard.clear();
    let before = asked();
    let long = "Yes. It leaves at 4.30 today. Bring the blue ticket. Shall I book it?";
    let answers = vec![Said::Silence, Said::Silence];
    say(10, "long", long, answers);
    assert!(caller.hear_until(|h| heard_mark(h, "resp:long")));
    assert_eq!(
        since(before),
        [
            "Yes.",
            "Yes.",
            "Yes.",
            "It leaves at 4.30 today.",
            "Bring the blue ticket.",
            "Shall I book it?"
        ]
    );
    assert_eq!(played(&caller.heard), 4 * whole);
    caller.acknowledge_mark(&host);

    // A request that gets stuck is given up on in time for another.
    let before = asked();
    let (unstick, stuck) = mpsc::channel();
    say(13, "stuck", "Hold on.", vec![Said::LateOutage(stuck)]);
    assert!(caller.hear_within(WAIT, |h| heard_mark(h, "resp:stuck")));
    assert_eq!(since(before), ["Hold on.", "Hold on."]);
    unstick.send(()).unwrap();
    caller.acknowledge_mark(&host);

    // It ends where a sentence can't be finished, without skipping to the next.
    let before = asked();
    say(11, "part", long, vec![Said::Whole, Said::BrokenOff]);
    assert!(caller.hear_until(|h| heard_mark(h, "cut:resp:part")));
    assert_eq!(asked(), before + 2);
    caller.acknowledge_mark(&host);

    // Talking over one sentence stops the rest from being asked for.
    caller.heard.clear();
    let before = asked();
    let (go_on, rest) = mpsc::channel();
    say(12, "over", long, vec![Said::Whole, Said::Halfway(rest)]);
    assert!(caller.hear_until(|h| played(h) > whole));
    cloud.push(json!({"type": "input_audio_buffer.speech_started", "item_id": "over"}));
    assert!(host.recv_method(method::BARGE_IN, WAIT).is_some());
    go_on.send(()).unwrap();
    cloud.push(
        json!({"type": "conversation.item.input_audio_transcription.completed",
        "item_id": "over", "transcript": "Yes, book it."}),
    );
    assert_eq!(inbound_text(&host), "Yes, book it.");
    say(13, "booked", "Booked.", vec![]);
    assert!(caller.hear_until(|h| heard_mark(h, "resp:booked")));
    assert_eq!(since(before)[2..], ["Booked."]);

    assert!(cloud.frames_of("response.create").is_empty());
    assert!(cloud.frames_of("response.cancel").is_empty());
    let log = serde_json::to_string(&telemetry.events()).unwrap();
    for private in ["market", "moment", "Goodbye", OPENAI_KEY] {
        assert!(!log.contains(private), "{private} leaked into telemetry");
    }
    sense.stop();
}

#[test]
fn a_late_host_receipt_does_not_delay_stopping_an_unheard_speech_reply() {
    speech_model_readback(true, false);
}

#[test]
fn a_retry_before_interruption_does_not_retry_afterwards() {
    speech_model_readback(false, true);
}

#[test]
fn a_late_first_sound_retries_only_the_next_reply_not_the_stopped_one() {
    let (cloud, addr) = FakeCloud::start();
    let telemetry = Arc::new(MemorySink::default());
    let mut cfg = bridge_config(addr);
    cfg.on_azure(&format!("http://{addr}"));
    cfg.realtime_model = "rt".into();
    cfg.speech_model = Some("tts".into());
    let bridge = Arc::new(TwilioRealtimeBridge::new(cfg, Arc::clone(&telemetry) as _));
    let (host, sense, _audio) = start_sense(bridge, Arc::clone(&telemetry));
    let mut caller = dial_in(sense.local_addr().unwrap(), "CA-LATE");
    assert_eq!(inbound_text(&host), "[call connected]");

    let (arrived, arrivals) = mpsc::channel();
    let (receipt, delayed_receipt) = mpsc::channel();
    *cloud.held_speech.lock().unwrap() = Some(HeldSpeech {
        arrived,
        release: delayed_receipt,
    });
    let (finish_stopped, stopped) = mpsc::channel();
    cloud
        .speech_answers
        .lock()
        .unwrap()
        .push_back(Said::LateOutage(stopped));
    assert!(host.push(
        method::OUTBOUND,
        &outbound(&host, "CA-LATE", "stopped", "One more thing."),
        Some(1),
    ));
    arrivals.recv_timeout(WAIT).unwrap();
    let interrupted = Instant::now();
    cloud.push(json!({"type": "input_audio_buffer.speech_started", "item_id": "interrupt"}));
    assert!(host.recv_response(1, WAIT).unwrap().is_ok());
    assert!(host.recv_method(method::BARGE_IN, WAIT).is_some());
    assert!(interrupted.elapsed() < WAIT);
    assert!(
        telemetry
            .events()
            .iter()
            .any(|e| { e.name == "reply_stopped" && e.attrs["response_id"] == "resp:stopped" })
    );
    cloud.push(
        json!({"type": "conversation.item.input_audio_transcription.completed",
        "item_id": "interrupt", "transcript": "Yes?"}),
    );
    assert_eq!(inbound_text(&host), "Yes?");

    // Keep the next reply silent through the real speech timeout. Its retry is legitimate;
    // neither that request nor its answer may be mistaken for a retry of the stopped reply.
    let (finish_late, late) = mpsc::channel();
    cloud
        .speech_answers
        .lock()
        .unwrap()
        .extend([Said::LateOutage(late), Said::Whole]);
    assert!(host.push(
        method::OUTBOUND,
        &outbound(&host, "CA-LATE", "next", "Nearly done."),
        Some(2),
    ));
    assert!(wait_until(WAIT, || cloud.speech.lock().unwrap().len() >= 2));
    receipt.send(()).unwrap();
    finish_stopped.send(()).unwrap();
    assert!(recv_response(&host, 2, WAIT).is_ok());
    assert!(caller.hear_within(WAIT, |h| heard_mark(h, "resp:next")));
    assert_eq!(played(&caller.heard), spoken().len() / 2 / 3);
    assert!(!heard_mark(&caller.heard, "resp:stopped"));
    caller.acknowledge_mark(&host);
    finish_late.send(()).unwrap();
    let requests: Vec<_> = cloud
        .speech
        .lock()
        .unwrap()
        .iter()
        .map(|r| r["input"].clone())
        .collect();
    assert_eq!(
        requests,
        ["One more thing.", "Nearly done.", "Nearly done."]
    );
    sense.stop();
}

#[test]
fn speech_reaches_the_phone_whole_and_without_the_sounds_it_cannot_carry() {
    let loudness = |mulaw: &[u8]| {
        let sum: f64 = mulaw
            .iter()
            .map(|&b| f64::from(mulaw_to_pcm16(b)).powi(2))
            .sum();
        (sum / mulaw.len() as f64).sqrt()
    };
    let on_the_phone = |pcm: &[u8], piece: usize| {
        let mut to_phone = ToPhone::default();
        let mut mulaw: Vec<u8> = pcm.chunks(piece).flat_map(|p| to_phone.feed(p)).collect();
        mulaw.extend(to_phone.finish());
        mulaw
    };
    let voice = pcm_tone(1_000.0, 24_000);
    let heard = on_the_phone(&voice, 4_800);
    assert_eq!(heard.len(), 8_000);
    assert!((loudness(&heard) - 7_071.0).abs() < 100.0);
    assert_eq!(heard, on_the_phone(&voice, 7), "whatever the pieces");
    // At 8 kHz a 6 kHz hiss would come back as a 2 kHz whistle.
    assert!(loudness(&on_the_phone(&pcm_tone(6_000.0, 24_000), 4_800)) < 100.0);
}

#[test]
fn readback_distinguishes_changed_words_from_missing_audio_transcripts() {
    let (cloud, addr) = FakeCloud::start();
    let telemetry = Arc::new(MemorySink::default());
    let bridge = Arc::new(TwilioRealtimeBridge::new(
        bridge_config(addr),
        Arc::clone(&telemetry) as _,
    ));
    let (host, sense, _audio) = start_sense(bridge, Arc::clone(&telemetry));
    let mut caller = dial_in(sense.local_addr().unwrap(), "CA-PARTS");
    assert_eq!(inbound_text(&host), "[call connected]");

    for (n, status, line, first, second) in [
        (1, "completed", "Go east.", "Go", json!("west")),
        (2, "completed", "Go east.", "Go", Value::Null),
        (3, "incomplete", "Go east.", "Go", json!("north")),
        (4, "completed", "Go east.", "Go", json!("east.")),
        (5, "completed", "Te pago.", "Te", json!("pago\u{301}.")),
        (6, "completed", "Zoë naps.", "Zoe\u{308}", json!("naps.")),
        (7, "completed", "Zoë naps.", "Zoe", json!("naps.")),
        (8, "completed", "Until nine.", "Until", json!("9.")),
        (9, "completed", "Until nine.", "Until", json!("5.")),
    ] {
        cloud.hold_next_reply.store(true, Ordering::SeqCst);
        let reply = outbound(&host, "CA-PARTS", &n.to_string(), line);
        assert!(host.push(method::OUTBOUND, &reply, Some(n)));
        recv_response(&host, n, WAIT).unwrap();
        assert!(caller.hear_until(|h| of_event(h, "media").len() == n as usize));
        let id = format!("rt-{n}");
        // An unrelated response cannot borrow the id of a reply already in flight.
        cloud.push(json!({"type":"response.created", "response":{"id":"other",
            "metadata":{"ouro_response_id":format!("resp:{n}")}}}));
        cloud.push(
            json!({"type":"response.output_audio.delta", "response_id":"other",
            "delta":reply_audio(99)}),
        );
        cloud.push(
            json!({"type":"response.output_audio_transcript.done", "response_id":id,
            "output_index":0, "content_index":0, "transcript":first}),
        );
        cloud.push(
            json!({"type":"response.output_audio_transcript.done", "response_id":"other",
            "output_index":0, "content_index":1, "transcript":"east"}),
        );
        cloud
            .push(json!({"type":"response.done", "response":{"id":"other", "status":"completed"}}));
        let done = json!({"type":"response.done", "response":{
            "id":id, "status":status, "output":[{"role":"assistant", "content":[
                {"type":"audio"}, {"type":"audio", "transcript":second},
                {"type":"text", "text":"not audio"}
            ]}]
        }});
        cloud.push(done.clone());
        cloud.push(done);
        let prefix = if status == "completed" { "" } else { "cut:" };
        assert!(caller.hear_until(|h| heard_mark(h, &format!("{prefix}resp:{n}"))));
        assert_eq!(of_event(&caller.heard, "media").len(), n as usize);
        caller.acknowledge_mark(&host);
    }
    // Fence the last completion on the model socket, independently of Twilio's mark.
    cloud.push(
        json!({"type":"conversation.item.input_audio_transcription.completed",
        "item_id":"fence", "transcript":"Thanks."}),
    );
    assert_eq!(inbound_text(&host), "Thanks.");
    let mut events = telemetry.events();
    let logged = serde_json::to_string(&events).unwrap().to_lowercase();
    for private in ["east", "west", "north", "pago", "naps", "until", "nine"] {
        assert!(!logged.contains(private), "speech leaked into telemetry");
    }
    events.retain(|e| e.name == "reply_transcript");
    assert_eq!(events.len(), 8);
    assert_eq!(events[0].attrs["response_id"], "resp:1");
    assert_eq!(events[0].attrs["result"], "mismatch");
    assert_eq!(events[0].attrs["expected_words"], 2);
    assert_eq!(events[0].attrs["reported_words"], 2);
    assert_eq!(events[1].attrs["response_id"], "resp:2");
    assert_eq!(events[1].attrs["result"], "unavailable");
    assert_eq!(events[1].attrs["reported_words"], Value::Null);
    assert_eq!(events[2].attrs["response_id"], "resp:4");
    assert_eq!(events[2].attrs["result"], "match");
    assert_eq!(events[2].attrs["expected_words"], 2);
    assert_eq!(events[2].attrs["reported_words"], 2);
    assert_eq!(events[3].attrs["response_id"], "resp:5");
    assert_eq!(events[3].attrs["result"], "mismatch");
    assert_eq!(events[3].attrs["reported_words"], 2);
    // An accent stored another way is the same word; a missing one is not. A number written
    // another way is neither a match nor a changed word.
    for (event, (id, result)) in events[4..].iter().zip([
        ("resp:6", "match"),
        ("resp:7", "mismatch"),
        ("resp:8", "number_style"),
        ("resp:9", "mismatch"),
    ]) {
        assert_eq!(event.attrs["response_id"], id);
        assert_eq!(event.attrs["result"], result, "{id}");
        assert_eq!(event.attrs["expected_words"], 2);
        assert_eq!(event.attrs["reported_words"], 2);
    }
    sense.stop();
}

#[test]
fn a_caller_who_speaks_before_a_reply_makes_a_sound_never_hears_it() {
    let (cloud, cloud_addr) = FakeCloud::start();
    let telemetry = Arc::new(MemorySink::default());
    let bridge = Arc::new(TwilioRealtimeBridge::new(
        bridge_config(cloud_addr),
        Arc::clone(&telemetry) as _,
    ));
    let (host, sense, _audio) = start_sense(bridge, telemetry);
    let mut caller = dial_in(sense.local_addr().unwrap(), "CA1");
    assert_eq!(inbound_text(&host), "[call connected]");

    // The model has been asked for the reply. They speak before it answers, then after.
    for (n, speaks_first) in [(1u64, true), (2, false)] {
        let ours = format!("resp:speak-{n}");
        cloud.ignore_next_reply.store(true, Ordering::SeqCst);
        assert!(host.push(
            method::OUTBOUND,
            &outbound(&host, "CA1", &format!("speak-{n}"), "We open at nine."),
            Some(n)
        ));
        assert!(recv_response(&host, n, WAIT).is_ok());
        assert!(wait_until(WAIT, || cloud
            .frames_of("response.create")
            .iter()
            .any(|f| f["event_id"] == ours)));
        let id = format!("rt-{n}");
        let started = json!({"type": "response.created", "response": {
            "id": id, "metadata": {"ouro_response_id": ours}}});
        let item = format!("item-{n}");
        let speaks = json!({"type": "input_audio_buffer.speech_started", "item_id": item});
        let events = if speaks_first {
            [speaks, started]
        } else {
            [started, speaks]
        };
        for event in events {
            cloud.push(event);
        }
        cloud.push(
            json!({"type": "response.output_audio.delta", "response_id": id,
            "delta": reply_audio(1)}),
        );
        cloud.push(json!({"type": "response.done",
            "response": {"id": id, "status": "cancelled"}}));

        assert!(caller.hear_until(|h| of_event(h, "clear").len() == n as usize));
        assert!(host.recv_method(method::BARGE_IN, WAIT).is_some());
        assert!(wait_until(WAIT, || cloud
            .frames_of("response.cancel")
            .iter()
            .any(|f| f["response_id"] == id)));
        // The transcript follows the audio on the model's socket, so all of it is handled.
        cloud.push(json!({
            "type": "conversation.item.input_audio_transcription.completed",
            "item_id": item, "transcript": "Wait."
        }));
        assert_eq!(inbound_text(&host), "Wait.");
        caller.hear_within(Duration::from_millis(200), |_| false);
        assert!(of_event(&caller.heard, "media").is_empty());
        assert!(of_event(&caller.heard, "mark").is_empty());
    }
    sense.stop();
}

#[test]
fn a_dropped_model_socket_reconnects_and_the_callers_audio_arrives_in_order() {
    let (cloud, cloud_addr) = FakeCloud::start();
    let telemetry = Arc::new(MemorySink::default());
    let bridge = Arc::new(TwilioRealtimeBridge::new(
        bridge_config(cloud_addr),
        Arc::clone(&telemetry) as _,
    ));
    let (host, sense, _audio) = start_sense(bridge, Arc::clone(&telemetry));
    let mut caller = dial_in(sense.local_addr().unwrap(), "CA2");
    assert_eq!(inbound_text(&host), "[call connected]");
    assert!(wait_until(WAIT, || cloud.sessions.load(Ordering::SeqCst) == 1));

    // A reply that is playing when the model drops ends there, so the floor is free again.
    cloud.hold_next_reply.store(true, Ordering::SeqCst);
    let reply = outbound(&host, "CA2", "cut-off", "One moment.");
    assert!(host.push(method::OUTBOUND, &reply, Some(1)));
    assert!(recv_response(&host, 1, WAIT).is_ok());
    assert!(caller.hear_until(|h| !of_event(h, "media").is_empty()));

    let audio = voiced_frames(6, 2_000.0);
    caller.media(&audio[0]);
    assert!(wait_until(WAIT, || cloud
        .frames_of("input_audio_buffer.append")
        .len()
        == 1));
    cloud.drop_now.store(true, Ordering::SeqCst);
    assert!(wait_until(WAIT, || telemetry
        .events()
        .iter()
        .any(|e| e.name == "model_link_dropped")));
    assert!(caller.hear_until(|h| heard_mark(h, "cut:resp:cut-off")));
    for frame in &audio[1..] {
        caller.media(frame);
    }
    assert!(wait_until(WAIT, || cloud.sessions.load(Ordering::SeqCst) == 2));
    assert!(wait_until(WAIT, || cloud
        .frames_of("input_audio_buffer.append")
        .len()
        == 6));
    assert_eq!(cloud.heard(), a_moment_later(&audio));
    assert_eq!(cloud.frames_of("session.update").len(), 2);
    assert!(
        telemetry
            .events()
            .iter()
            .any(|e| e.name == "model_link_restored")
    );

    // The caller hangs up: the stream closes and so does the model session.
    caller.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    assert!(caller.closed());
    assert!(wait_until(WAIT, || cloud
        .closed_sessions
        .load(Ordering::SeqCst)
        >= 1));
    sense.stop();
}

#[test]
fn a_model_that_cannot_be_reached_ends_the_call_instead_of_leaving_dead_air() {
    let (cloud, cloud_addr) = FakeCloud::start();
    let telemetry = Arc::new(MemorySink::default());
    let mut cfg = bridge_config(cloud_addr);
    let bridge = Arc::new(TwilioRealtimeBridge::new(
        cfg.clone(),
        Arc::clone(&telemetry) as _,
    ));
    let (host, sense, _audio) = start_sense(bridge, Arc::clone(&telemetry));
    let listen = sense.local_addr().unwrap();

    // Mid-call, the model goes away for good: after its reconnect attempts the call is hung
    // up through Twilio.
    let _caller = dial_in(listen, "CA3");
    assert_eq!(inbound_text(&host), "[call connected]");
    assert!(wait_until(WAIT, || cloud.sessions.load(Ordering::SeqCst) == 1));
    cloud.refuse_sessions.store(true, Ordering::SeqCst);
    cloud.drop_now.store(true, Ordering::SeqCst);
    assert!(wait_until(WAIT, || telemetry
        .events()
        .iter()
        .any(
            |e| e.name == "model_link_lost" && e.attrs["call_id"] == "CA3"
        )));
    assert!(wait_until(WAIT, || cloud.rest_calls().iter().any(
        |(_, path, form)| { path.ends_with("/Calls/CA3.json") && form["Status"] == "completed" }
    )));
    sense.stop();

    // A fresh sense whose model endpoint is down cannot hold a call: the stream closes at
    // `start` and Twilio's fallback tells the caller.
    let closed = RefusingAddress::hold();
    cfg.openai_api_base = format!("http://{}", closed.addr());
    let bridge = Arc::new(TwilioRealtimeBridge::new(cfg, Arc::clone(&telemetry) as _));
    let (_host, sense, _audio) = start_sense(bridge, Arc::clone(&telemetry));
    let mut caller = dial_in(sense.local_addr().unwrap(), "CA4");
    assert!(caller.closed());
    assert!(
        telemetry
            .events()
            .iter()
            .any(|e| e.name == "media_attach_failed" && e.attrs["call_id"] == "CA4")
    );
    assert_eq!(sense.handler().active_calls(), 0);
    assert_eq!(
        sense.client().counters().get("inbound_sent"),
        None,
        "a failed attachment must not invite a greeting"
    );
    sense.stop();
}

/// A sense that keeps its files in `folder`, for a test that starts it again, and what makes its
/// host refuse connections. The host takes every message itself if `takes_all`.
fn start_in(
    folder: &std::path::Path,
    cloud: SocketAddr,
    takes_all: bool,
) -> (VoiceSense, MockHost, MockConnector) {
    let telemetry = Arc::new(MemorySink::default());
    let bridge = TwilioRealtimeBridge::new(bridge_config(cloud), Arc::clone(&telemetry) as _);
    let folder = folder.to_path_buf();
    let cfg = VoiceConfig::new("assistant", "127.0.0.1:0", BASE_URL, TWILIO_TOKEN, folder);
    let (host, connector) = MockHost::new("tok-voice", Limits::default(), takes_all);
    let doors = connector.share();
    let connector = Arc::new(connector);
    let sense =
        VoiceSense::start(cfg, "tok-voice", connector, Arc::new(bridge), telemetry).unwrap();
    assert!(sense.client().wait_connected(WAIT));
    (sense, host, doors)
}

/// The host goes away, and turns the next `refusals` connections down.
fn host_goes(sense: &VoiceSense, host: &MockHost, doors: &MockConnector, refusals: u32) {
    MockHost::refuse_next(doors, refusals);
    host.drop_connection();
    let gone = || !sense.client().wait_connected(Duration::ZERO);
    assert!(wait_until(WAIT, gone));
}

/// Twilio asks what to do now the stream has closed, and is told to say sorry and hang up.
fn hears_sorry(listen: SocketAddr, call_id: &str) {
    hears_sorry_at(listen, BASE_URL, call_id);
}

fn hears_sorry_at(listen: SocketAddr, public_url: &str, call_id: &str) {
    let ended = [("CallSid", call_id), ("CallStatus", "in-progress")];
    let twiml = webhook_at(listen, public_url, "/stream-ended", &ended);
    assert!(
        twiml.contains("<Say>Sorry, I can&apos;t talk right now. Please call again later.</Say>")
            && twiml.contains("<Hangup/>"),
        "{twiml}"
    );
}

#[test]
fn a_caller_the_host_cannot_be_told_of_hears_so_and_the_agent_learns_they_rang() {
    let (_cloud, cloud_addr) = FakeCloud::start();
    let audio = tempfile::tempdir().unwrap();
    let start = || start_in(audio.path(), cloud_addr, true);
    let (sense, host, doors) = start();
    let listen = sense.local_addr().unwrap();

    // The host is back before anyone would give up: the call goes on.
    host_goes(&sense, &host, &doors, 3);
    let mut caller = dial_in(listen, "CA-BLIP");
    assert_eq!(inbound_text(&host), "[call connected]");
    assert!(!caller.closed_within(Duration::from_secs(6)));
    caller.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    assert!(caller.closed());

    // The host stays away: the line ends with a word of why.
    host_goes(&sense, &host, &doors, 1000);
    let mut caller = dial_in(listen, "CA-DOWN");
    assert!(caller.closed_within(Duration::from_secs(10)));
    hears_sorry(listen, "CA-DOWN");

    // Somebody hangs up before that. Nobody is waiting then, so the host is left to its back-off.
    let unreached = audio.path().join("unreached");
    let mut caller = dial_in(listen, "CA-GONE");
    std::thread::sleep(Duration::from_millis(500));
    caller.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    assert!(caller.closed());
    assert!(unreached.join("CAGONE.json").exists());
    std::thread::sleep(Duration::from_secs(2));
    let tries = || sense.client().counters()["reconnects"];
    let before = tries();
    std::thread::sleep(Duration::from_secs(2));
    assert!(tries() - before <= 3, "{}", tries() - before);

    // An update starts the sense again along with the host, which then hears of both calls and
    // how the first ended, once.
    sense.stop();
    let (sense, host, _doors) = start();
    let told: Vec<String> = (0..3).map(|_| inbound_text(&host)).collect();
    let rang = told.iter().filter(|text| *text == "[call connected]");
    assert_eq!(rang.count(), 2, "{told:?}");
    assert!(
        told.iter()
            .any(|t| t.contains("Sorry, I can't talk right now.") && t.contains("the line ended")),
        "{told:?}"
    );
    let empty = || std::fs::read_dir(&unreached).unwrap().next().is_none();
    assert!(wait_until(WAIT, empty));
    sense.stop();
    let (sense, host, _doors) = start();
    let again = host.recv_method(method::INBOUND, Duration::from_millis(500));
    assert!(again.is_none(), "{again:?}");
    sense.stop();
}

#[test]
fn a_call_that_loses_the_host_ends_with_a_word_and_the_agent_has_what_was_said() {
    let (cloud, cloud_addr) = FakeCloud::start();
    let audio = tempfile::tempdir().unwrap();
    let (sense, host, doors) = start_in(audio.path(), cloud_addr, true);
    let listen = sense.local_addr().unwrap();
    let calls = |call_id, sessions| {
        let caller = dial_in(listen, call_id);
        assert_eq!(inbound_text(&host), "[call connected]");
        let on = || cloud.sessions.load(Ordering::SeqCst) == sessions;
        assert!(wait_until(WAIT, on));
        caller
    };

    // They say nothing, waiting for a reply. A host that is soon back changes nothing.
    let mut caller = calls("CA-QUIET", 1);
    host_goes(&sense, &host, &doors, 3);
    assert!(!caller.closed_within(Duration::from_secs(6)));
    // One that stays away ends the line, once they have heard out what was being said.
    let reply = outbound(&host, "CA-QUIET", "speak-1", "Let me look.");
    assert!(host.push(method::OUTBOUND, &reply, Some(1)));
    assert!(caller.hear_until(|h| heard_mark(h, "resp:speak-1")));
    host_goes(&sense, &host, &doors, 1000);
    assert!(!caller.closed_within(Duration::from_secs(6)));
    let heard = json!({"event": "mark", "streamSid": "MZ1", "mark": {"name": "resp:speak-1"}});
    caller.send(&heard);
    assert!(caller.closed());
    hears_sorry(listen, "CA-QUIET");

    // They go on talking: they are heard out too, and none of it is lost.
    MockHost::refuse_next(&doors, 0);
    sense.client().connect_now();
    assert!(sense.client().wait_connected(WAIT));
    let note = inbound_text(&host);
    assert!(note.contains("broke off because you couldn't"), "{note}");
    let mut caller = calls("CA-TALKS", 2);
    host_goes(&sense, &host, &doors, 1000);
    cloud.writes_down("i1", "Can you make it three?");
    cloud.starts_talking("i2");
    assert!(!caller.closed_within(Duration::from_secs(6)));
    cloud.writes_down("i2", "Four would do too.");
    assert!(caller.closed());
    hears_sorry(listen, "CA-TALKS");

    // An update starts the sense again before the host has heard any of it.
    sense.stop();
    let (sense, host, _doors) = start_in(audio.path(), cloud_addr, true);
    assert_eq!(inbound_text(&host), "Can you make it three?");
    assert_eq!(inbound_text(&host), "Four would do too.");
    let note = inbound_text(&host);
    assert!(note.contains("broke off because you couldn't"), "{note}");
    sense.stop();
}

#[test]
fn a_host_that_is_there_but_busy_does_not_end_the_call() {
    let (cloud, cloud_addr) = FakeCloud::start();
    let audio = tempfile::tempdir().unwrap();
    let (sense, host, _doors) = start_in(audio.path(), cloud_addr, false);
    let listen = sense.local_addr().unwrap();
    let busy = || RpcError::new(code::BACKPRESSURE, "all turns busy");
    let taken = json!({"accepted": true, "duplicate": false, "seq": 1});
    let mut caller = dial_in(listen, "CA-BUSY");
    assert!(host.answer(next_message(&host).0, &taken));
    let on = || cloud.sessions.load(Ordering::SeqCst) == 1;
    assert!(wait_until(WAIT, on));
    cloud.writes_down("i1", "Can you make it three?");
    let since = Instant::now();
    while since.elapsed() < Duration::from_secs(7) {
        assert!(host.refuse(next_message(&host).0, busy()));
    }
    assert!(host.answer(next_message(&host).0, &taken));
    assert!(!caller.closed_within(Duration::from_secs(1)));

    // Still busy as the sense stops: what waits goes in order at the next start.
    cloud.writes_down("i2", "Four would do too.");
    assert!(host.refuse(next_message(&host).0, busy()));
    let stopping = std::thread::spawn(move || sense.stop());
    assert!(caller.closed());
    hears_sorry(listen, "CA-BUSY");
    while !stopping.is_finished() {
        let again = host.recv_method(method::INBOUND, Duration::from_millis(50));
        if let Some(Frame::Request { id, params, .. }) = again {
            assert_eq!(params["content_blocks"][0]["text"], "Four would do too.");
            host.refuse(id, busy());
        }
    }
    stopping.join().unwrap();
    let (sense, host, _doors) = start_in(audio.path(), cloud_addr, true);
    assert_eq!(inbound_text(&host), "Four would do too.");
    let note = inbound_text(&host);
    assert!(note.contains("your voice sense was stopping"), "{note}");
    sense.stop();
}

#[test]
fn a_stopping_sense_tells_its_callers_so_before_it_goes() {
    let (cloud, cloud_addr) = FakeCloud::start();
    let audio = tempfile::tempdir().unwrap();
    let (sense, host, _doors) = start_in(audio.path(), cloud_addr, true);
    let listen = sense.local_addr().unwrap();
    let mut caller = dial_in(listen, "CA-OPEN");
    assert_eq!(inbound_text(&host), "[call connected]");
    let on = || cloud.sessions.load(Ordering::SeqCst) == 1;
    assert!(wait_until(WAIT, on));
    let reply = outbound(&host, "CA-OPEN", "speak-1", "Let me look.");
    assert!(host.push(method::OUTBOUND, &reply, Some(1)));
    assert!(caller.hear_until(|h| heard_mark(h, "resp:speak-1")));
    // They interrupt it, and the sense tells the host so.
    cloud.starts_talking("i1");
    assert!(host.recv_method(method::BARGE_IN, WAIT).is_some());
    // As it is told to stop: they finish their sentence first.
    let stopping = std::thread::spawn(move || sense.stop());
    assert!(!caller.closed_within(Duration::from_millis(300)));
    cloud.writes_down("i1", "Can you make it three?");
    assert!(caller.closed());
    let rings = [("CallSid", "CA-NEW"), ("From", "+15550101")];
    let twiml = webhook(listen, "/incoming", &rings);
    assert!(twiml.contains("I can&apos;t talk right now"), "{twiml}");
    hears_sorry(listen, "CA-OPEN");
    stopping.join().unwrap();
    assert_eq!(inbound_text(&host), "Can you make it three?");
    let note = inbound_text(&host);
    assert!(note.contains("your voice sense was stopping"), "{note}");
}

/// An actuator whose `detach` says it was entered, then holds the stream's thread there until
/// the test lets it go, so the test can look at the call mid-teardown.
struct HeldDetach {
    entered: Mutex<Sender<String>>,
    release: Mutex<Receiver<()>>,
}

impl CallControlSink for HeldDetach {
    fn media_actuator(&self) -> Option<&str> {
        Some("held-detach")
    }
    fn attach(&self, _leg: CallLeg) -> Result<(), RpcError> {
        Ok(())
    }
    fn detach(&self, call_id: &str) {
        let _ = self.entered.lock().unwrap().send(call_id.into());
        let _ = self.release.lock().unwrap().recv_timeout(WAIT);
    }
    fn speak(&self, _: &str, _: &str, _: &str) -> Result<(), RpcError> {
        Ok(())
    }
    fn forward_caller_audio(
        &self,
        _: &str,
        _: &ouro_voice_sense::reconnect::AudioChunk,
    ) -> Result<(), RpcError> {
        Ok(())
    }
    fn cancel_response(&self, _: &str, _: &Value, _: Option<&Value>) -> Result<(), RpcError> {
        Ok(())
    }
    fn send_dtmf(&self, _: &str, _: &str) -> Result<(), RpcError> {
        Ok(())
    }
    fn transfer_call(&self, _: &str, _: &str, _: bool) -> Result<(), RpcError> {
        Ok(())
    }
    fn hangup(&self, _: &str, _: &str) -> Result<(), RpcError> {
        Ok(())
    }
}

#[test]
fn the_sense_ends_a_call_before_it_closes_the_stream() {
    let (entered_tx, entered) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let control = Arc::new(HeldDetach {
        entered: Mutex::new(entered_tx),
        release: Mutex::new(release_rx),
    });
    let (_host, sense, _audio) = start_sense(control, Arc::new(MemorySink::default()));
    let mut caller = dial_in(sense.local_addr().unwrap(), "CA6");
    assert!(wait_until(WAIT, || sense.handler().active_calls() == 1));

    // A second `start` without a token is refused, so the sense closes the stream itself
    // while the call is still registered and attached.
    caller.send(&json!({"event": "start", "start": {"callSid": "CA6", "streamSid": "MZ1"}}));
    assert_eq!(entered.recv_timeout(WAIT).unwrap(), "CA6");

    // Teardown is under way and held at `detach`: the call is already over, and the caller
    // has not been told the stream closed.
    assert_eq!(sense.handler().active_calls(), 0);
    assert!(
        !caller.closed_within(Duration::from_millis(250)),
        "the stream closed before the call's teardown finished"
    );

    release.send(()).unwrap();
    assert!(caller.closed());
    sense.stop();
}

#[test]
fn the_media_stream_refuses_a_start_without_a_valid_token_and_unknown_upgrades() {
    let (_cloud, cloud_addr) = FakeCloud::start();
    let bridge = Arc::new(TwilioRealtimeBridge::new(
        bridge_config(cloud_addr),
        Arc::new(NullSink),
    ));
    let telemetry = Arc::new(MemorySink::default());
    let (_host, sense, _audio) = start_sense(bridge, Arc::clone(&telemetry));
    let listen = sense.local_addr().unwrap();

    let mut forged = TwilioPeer::connect(listen);
    forged.send(&json!({"event": "start", "start": {
        "callSid": "CA9", "streamSid": "MZ9", "customParameters": {"OuroToken": "forged"}
    }}));
    assert!(forged.closed());
    assert!(
        telemetry
            .events()
            .iter()
            .any(|e| e.name == "media_stream_rejected"
                && e.attrs["reason"] == "invalid_stream_token")
    );

    let stream = TcpStream::connect(listen).unwrap();
    let refused = tungstenite::client::client(format!("ws://{listen}/elsewhere"), stream);
    assert!(refused.is_err());
    sense.stop();
}

/// `ureq` 2 without its `json` feature: parse the body by hand.
trait JsonBody {
    fn into_json_value(self) -> Value;
}

impl JsonBody for ureq::Response {
    fn into_json_value(self) -> Value {
        serde_json::from_str(&self.into_string().unwrap()).unwrap()
    }
}

#[test]
fn the_bridge_refuses_effects_on_calls_it_does_not_hold_and_reports_twilio_failures() {
    let (_cloud, cloud_addr) = FakeCloud::start();
    let bridge = TwilioRealtimeBridge::new(bridge_config(cloud_addr), Arc::new(NullSink));
    let chunk = ouro_voice_sense::reconnect::AudioChunk {
        seq: 1,
        timestamp_ms: 0,
        duration_ms: 20,
        bytes: vec![0xff; 160],
    };
    for err in [
        bridge.speak("CA-X", "resp:1", "hi").unwrap_err(),
        bridge.forward_caller_audio("CA-X", &chunk).unwrap_err(),
        bridge.send_dtmf("CA-X", "1").unwrap_err(),
    ] {
        assert_eq!(err.code, code::TERMINAL);
        assert_eq!(err.message, "no media stream for this call");
    }
    // Nothing is playing on a call that is gone, so there is nothing to stop.
    assert_eq!(
        bridge.cancel_response("CA-X", &json!({"type": "response.cancel"}), None),
        Ok(())
    );
    bridge.detach("CA-X");

    let gone = bridge.hangup("CA-GONE", "done").unwrap_err();
    assert_eq!(gone.code, code::TERMINAL);
    assert_eq!(
        gone.message,
        "Twilio refused the hang-up (HTTP 404): The requested resource was not found"
    );

    let closed = RefusingAddress::hold();
    let mut offline = bridge_config(cloud_addr);
    offline.twilio_api_base = format!("http://{}", closed.addr());
    let offline = TwilioRealtimeBridge::new(offline, Arc::new(NullSink));
    let err = offline
        .transfer_call("CA1", "+15550155", false)
        .unwrap_err();
    assert_eq!(err.code, code::RETRYABLE);
    assert!(
        err.message
            .starts_with("could not reach Twilio for the transfer"),
        "{}",
        err.message
    );
}

#[test]
fn malformed_requests_get_a_plain_http_error() {
    let (_host, sense, _audio) = start_sense(
        Arc::new(UnconfiguredCallControl::default()),
        Arc::new(MemorySink::default()),
    );
    let listen = sense.local_addr().unwrap();
    let send = |raw: &[u8]| {
        let mut s = TcpStream::connect(listen).unwrap();
        s.write_all(raw).unwrap();
        let _ = s.shutdown(std::net::Shutdown::Write);
        let mut out = String::new();
        let _ = std::io::Read::read_to_string(&mut s, &mut out);
        out
    };
    assert!(
        send(b"POST /incoming HTTP/1.1\r\nContent-Length: 999999999\r\n\r\n")
            .starts_with("HTTP/1.1 413 Payload Too Large")
    );
    assert!(
        send(b"POST /incoming HTTP/1.1\r\nContent-Length: nope\r\n\r\n")
            .starts_with("HTTP/1.1 400 Bad Request")
    );
    assert!(
        send(b"POST /incoming HTTP/1.1\r\nContent-Length: 10\r\n\r\nshort")
            .starts_with("HTTP/1.1 400 Bad Request")
    );
    assert!(send(b"NOT HTTP\r\n\r\n").starts_with("HTTP/1.1 400 Bad Request"));
    assert!(send(b"GET / HTTP/1.1\r\n").starts_with("HTTP/1.1 400 Bad Request"));
    assert!(send(b"GET /nowhere HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404 Not Found"));
    sense.stop();
}

/// Sends all of `request`, then reads to the end of the reply. A connection that is reset instead
/// of ended is an error.
fn send_then_read(addr: SocketAddr, request: &[u8]) -> std::io::Result<String> {
    let mut caller = TcpStream::connect(addr)?;
    caller.set_read_timeout(Some(Duration::from_secs(30)))?;
    caller.write_all(request)?;
    let mut reply = String::new();
    std::io::Read::read_to_string(&mut caller, &mut reply)?;
    Ok(reply)
}

#[test]
fn a_caller_refused_while_still_sending_reads_the_refusal_and_then_the_end() {
    let (_host, sense, _audio) = start_sense(
        Arc::new(UnconfiguredCallControl::default()),
        Arc::new(MemorySink::default()),
    );
    let listen = sense.local_addr().unwrap();
    let sent = "x".repeat(8 * 1024 * 1024);
    for (head, status, why) in [
        (
            format!("Content-Length: {}\r\n\r\n", sent.len()),
            "413 Payload Too Large",
            "payload too large",
        ),
        (
            "Content-Length: nope\r\n\r\n".into(),
            "400 Bad Request",
            "bad content-length",
        ),
        (
            "X-Long: ".into(),
            "431 Request Header Fields Too Large",
            "request head too large",
        ),
        (
            "Transfer-Encoding: chunked\r\n\r\n".into(),
            "401 Unauthorized",
            "unauthorized",
        ),
        (
            "Upgrade: websocket\r\nSec-WebSocket-Key: k\r\n\r\n".into(),
            "404 Not Found",
            "not found",
        ),
    ] {
        let method = if status.starts_with("404") {
            "GET"
        } else {
            "POST"
        };
        let request = format!("{method} /incoming HTTP/1.1\r\n{head}{sent}");
        let reply =
            send_then_read(listen, request.as_bytes()).unwrap_or_else(|e| panic!("{status}: {e}"));
        assert!(
            reply.starts_with(&format!("HTTP/1.1 {status}\r\n")),
            "{reply}"
        );
        assert!(reply.ends_with(&format!("\r\n\r\n{why}")), "{reply}");
    }
    sense.stop();
}

/// Asks the sense to place a call; its result comes later, once the call is answered or fails.
fn place_call(host: &MockHost, request_id: &str, args: Value) {
    place_call_until(host, request_id, args, now_ms() + 60_000);
}

fn place_call_until(host: &MockHost, request_id: &str, args: Value, deadline: u64) {
    let req = ActionRequest {
        meta: host.meta(),
        request_id: request_id.into(),
        action: ActionName::VoicePlaceCall,
        args,
        deadline,
    };
    assert!(!ActionName::VoicePlaceCall.needs_authorization());
    assert!(host.push(method::ACTION_REQUEST, &req, None));
}

/// The next frames until one of each `methods` arrived, in whatever order they came.
fn frames(host: &MockHost, methods: &[&str]) -> BTreeMap<String, Value> {
    let mut got = BTreeMap::new();
    let deadline = Instant::now() + WAIT;
    while got.len() < methods.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        match host.recv(left) {
            Some(
                Frame::Request { method, params, .. } | Frame::Notification { method, params, .. },
            ) if methods.contains(&method.as_str()) => {
                got.insert(method, params);
            }
            Some(_) => {}
            None => panic!("only {:?} of {methods:?} arrived", got.keys()),
        }
    }
    got
}

fn placed_calls(cloud: &FakeCloud) -> Vec<BTreeMap<String, String>> {
    cloud
        .rest
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, p, _)| m == "POST" && p.ends_with("/Calls.json"))
        .map(|(_, _, form)| form.clone())
        .collect()
}

#[test]
fn a_placed_call_rings_from_the_agents_number_and_lands_on_the_incoming_media_path() {
    let (cloud, cloud_addr) = FakeCloud::start();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let listen_addr = listener.local_addr().unwrap();
    let public_url = format!("http://{listen_addr}");
    cloud.set_voice_url(format!("{public_url}/incoming"));
    let telemetry = Arc::new(MemorySink::default());
    let bridge = Arc::new(TwilioRealtimeBridge::new(
        bridge_config(cloud_addr),
        Arc::clone(&telemetry) as _,
    ));
    let (host, sense, _audio) =
        start_sense_at(bridge, Arc::clone(&telemetry), listener, &public_url);
    let listen = sense.local_addr().unwrap();
    let hello = host.handshakes.lock().unwrap().recv_timeout(WAIT).unwrap();
    assert!(
        hello
            .capabilities
            .actions
            .contains(&"voice_place_call".to_string())
    );

    // The agent calls someone. Twilio dials from the number whose calls come to this sense,
    // and will fetch the same `/incoming` once they pick up.
    place_call(
        &host,
        "place-1",
        json!({"to": " +15550142 ", "purpose": "to confirm Friday's order", "key": "k1"}),
    );
    // The fake records the POST before returning the SID that /incoming checks.
    assert!(wait_until(WAIT, || sense
        .handler()
        .dialer()
        .is_ringing("CA-OUT1")));
    // An update waits for a phone that rings, too.
    assert_eq!(ouro_sense_sdk::SenseHandler::live(&**sense.handler()), 1);
    let calls = placed_calls(&cloud);
    assert_eq!(calls.len(), 1);
    let form = &calls[0];
    assert_eq!(form["To"], "+15550142");
    assert_eq!(form["From"], "+15550199");
    assert_eq!(form["Url"], format!("{public_url}/incoming"));
    assert_eq!(form["StatusCallback"], format!("{public_url}/call-status"));
    assert_eq!(form["Timeout"], "30");

    // They pick up: the answer is admitted like an incoming call, with them as the other
    // party, and the agent is told it placed the call and should speak first.
    let twiml = webhook_at(
        listen,
        &public_url,
        "/incoming",
        &[
            ("CallSid", "CA-OUT1"),
            ("Direction", "outbound-api"),
            ("From", "+15550199"),
            ("To", "+15550142"),
        ],
    );
    // Picking up settles the dial even while the model handshake is blocked.
    let (entered_tx, entered) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    *cloud.handshake.lock().unwrap() = Some(HeldHandshake {
        entered: entered_tx,
        release: release_rx,
    });
    let mut callee = stream_at(listen, &public_url, "CA-OUT1", &twiml);
    entered.recv_timeout(WAIT).unwrap();
    let result = &frames(&host, &[method::ACTION_RESULT])[method::ACTION_RESULT];
    let before_attach = sense.client().counters();
    release.send(()).unwrap();
    assert_eq!(result["status"], "ok");
    assert_eq!(
        result["result"],
        json!({"call_id": "CA-OUT1", "to": "+15550142", "from": "+15550199", "outcome": "answered"})
    );
    assert_eq!(
        before_attach.get("inbound_sent"),
        None,
        "premature greeting"
    );

    // Reply as soon as the host is told to speak, without waiting for any model event.
    let inbound = &frames(&host, &[method::INBOUND])[method::INBOUND];
    assert!(host.push(
        method::OUTBOUND,
        &outbound(&host, "CA-OUT1", "hello-1", "Hi, it's Slugger."),
        Some(1)
    ));
    assert_eq!(
        recv_response(&host, 1, WAIT).unwrap()["external_message_id"],
        "resp:hello-1"
    );
    assert_eq!(inbound["sender_external_id"], "+15550142");
    assert_eq!(inbound["conversation_id"], "CA-OUT1");
    assert_eq!(
        inbound["content_blocks"][0]["text"],
        "[call connected: you called +15550142 and they picked up. Speak first: say who you are and why you're calling. You called to: to confirm Friday's order]"
    );
    assert_eq!(inbound["transport_meta"]["direction"], "outbound");
    // Whoever the agent called was let in by the call itself.
    assert_eq!(inbound["transport_meta"]["admitted"], true);
    assert_eq!(inbound["transport_meta"]["dialed_line"], "+15550199");
    assert!(callee.hear_until(|h| heard_mark(h, "resp:hello-1")));
    let trip = &callee.heard[1]["mark"]["name"];
    assert!(trip.as_str().unwrap().starts_with("trip:"), "{trip}");
    assert_eq!(
        callee.heard,
        [
            json!({"event": "media", "streamSid": "MZ1", "media": {"payload": reply_audio(1)}}),
            json!({"event": "mark", "streamSid": "MZ1", "mark": {"name": trip}}),
            json!({"event": "mark", "streamSid": "MZ1", "mark": {"name": "resp:hello-1"}}),
        ]
    );
    assert_eq!(cloud.frames_of("session.update").len(), 1);
    assert_eq!(cloud.frames_of("response.create").len(), 1);
    assert_eq!(sense.client().counters().get("inbound_sent"), Some(&1));

    // A retried request finds the call it already placed instead of dialing twice.
    place_call(
        &host,
        "place-1-retry",
        json!({"to": "+15550142", "key": "k1"}),
    );
    let retried = &frames(&host, &[method::ACTION_RESULT])[method::ACTION_RESULT];
    assert_eq!(retried["result"]["call_id"], "CA-OUT1");
    assert_eq!(placed_calls(&cloud).len(), 1);

    // A call nobody answers comes back with Twilio's final status, and is never admitted.
    place_call(&host, "place-2", json!({"to": "+15550143"}));
    assert!(wait_until(WAIT, || placed_calls(&cloud).len() == 2));
    webhook_at(
        listen,
        &public_url,
        "/call-status",
        &[("CallSid", "CA-OUT2"), ("CallStatus", "no-answer")],
    );
    let missed = &frames(&host, &[method::ACTION_RESULT])[method::ACTION_RESULT];
    assert_eq!(missed["result"]["outcome"], "no-answer");
    assert_eq!(missed["result"]["call_id"], "CA-OUT2");
    let late = webhook_at(
        listen,
        &public_url,
        "/incoming",
        &[("CallSid", "CA-OUT2"), ("Direction", "outbound-api")],
    );
    assert!(
        late.contains("<Hangup/>") && !late.contains("<Stream"),
        "{late}"
    );

    // Picked up and hung up before the stream started; a later status changes nothing on a
    // call already answered.
    place_call(&host, "place-3", json!({"to": "+15550144"}));
    assert!(wait_until(WAIT, || placed_calls(&cloud).len() == 3));
    webhook_at(
        listen,
        &public_url,
        "/call-status",
        &[("CallSid", "CA-OUT3"), ("CallStatus", "completed")],
    );
    let hung_up = &frames(&host, &[method::ACTION_RESULT])[method::ACTION_RESULT];
    assert_eq!(hung_up["result"]["outcome"], "hung-up");
    webhook_at(
        listen,
        &public_url,
        "/call-status",
        &[("CallSid", "CA-OUT1"), ("CallStatus", "completed")],
    );
    place_call(
        &host,
        "place-1-again",
        json!({"to": "+15550142", "key": "k1"}),
    );
    let again = &frames(&host, &[method::ACTION_RESULT])[method::ACTION_RESULT];
    assert_eq!(again["result"]["outcome"], "answered");

    // Another app's outbound call on the same account is not answered here.
    let foreign = webhook_at(
        listen,
        &public_url,
        "/incoming",
        &[("CallSid", "CA-ELSE"), ("Direction", "outbound-api")],
    );
    assert!(foreign.contains("<Hangup/>"), "{foreign}");
    assert!(telemetry.events().iter().any(|e| e.name == "call_refused"
        && e.attrs.get("reason") == Some(&json!("outbound_call_not_placed_here"))));

    // A number that isn't one is refused before anything is dialed.
    place_call(&host, "place-bad", json!({"to": "555-0142"}));
    let bad = &frames(&host, &[method::ACTION_RESULT])[method::ACTION_RESULT];
    assert_eq!(bad["status"], "error");
    assert_eq!(bad["error"]["code"], code::INVALID_PARAMS);
    assert!(
        bad["error"]["message"].as_str().unwrap().contains("E.164"),
        "{bad}"
    );
    assert_eq!(placed_calls(&cloud).len(), 3);
    callee.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    assert!(callee.closed());
    assert_eq!(sense.handler().active_calls(), 0);
    sense.stop();
}

struct CallbackRoute {
    health: SocketAddr,
    incoming: Mutex<SocketAddr>,
    hold: Mutex<Option<HeldHandshake>>,
}

fn hold_request(slot: &Mutex<Option<HeldHandshake>>) -> (Receiver<()>, Sender<()>) {
    let (entered_tx, entered) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    *slot.lock().unwrap() = Some(HeldHandshake {
        entered: entered_tx,
        release: release_rx,
    });
    (entered, release)
}

impl HttpService for CallbackRoute {
    fn request(&self, req: HttpRequest) -> HttpResponse {
        let signature = req.header("X-Twilio-Signature");
        let own_line = || {
            parse_form_urlencoded(&req.body)
                .get("From")
                .is_some_and(|from| from == "+15550199")
        };
        let target = if req.path() == "/incoming" && signature.is_some() && own_line() {
            *self.incoming.lock().unwrap()
        } else {
            self.health
        };
        let mut response =
            ureq::request(&req.method, &format!("http://{target}{}", req.target)).timeout(WAIT);
        if let Some(signature) = signature {
            response = response.set("X-Twilio-Signature", signature);
        }
        if let Some(content_type) = req.header("Content-Type") {
            response = response.set("Content-Type", content_type);
        }
        let result = if req.method == "POST" {
            response.send_bytes(&req.body)
        } else {
            response.call()
        };
        let response = match result {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(error) => panic!("test route to Voice failed: {error}"),
        };
        let held = self.hold.lock().unwrap().take();
        if let Some(held) = held {
            held.entered.send(()).unwrap();
            held.release.recv_timeout(WAIT).unwrap();
        }
        HttpResponse::new(
            response.status(),
            "application/json",
            response.into_string().unwrap().into_bytes(),
        )
    }

    fn upgrade(&self, _: HttpRequest, _: TcpStream, _: Vec<u8>) {
        panic!("this fixture only forwards Voice webhooks and health");
    }
}

#[test]
fn another_computers_phone_line_refuses_a_call_before_twilio_dials() {
    let (cloud, cloud_addr) = FakeCloud::start();
    let owner_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let owner_addr = owner_listener.local_addr().unwrap();
    let other_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let other_addr = other_listener.local_addr().unwrap();
    let route = Arc::new(CallbackRoute {
        health: owner_addr,
        incoming: Mutex::new(owner_addr),
        hold: Mutex::new(None),
    });
    let public = HttpListener::start("127.0.0.1:0", 4096, route.clone()).unwrap();
    let public_addr = public.local_addr();
    let public_url = format!("http://{public_addr}");
    cloud.set_voice_url(format!("{public_url}/incoming"));
    let start = |listener| {
        let telemetry = Arc::new(MemorySink::default());
        let bridge = Arc::new(TwilioRealtimeBridge::new(
            bridge_config(cloud_addr),
            Arc::clone(&telemetry) as _,
        ));
        let (host, sense, audio) =
            start_sense_at(bridge, Arc::clone(&telemetry), listener, &public_url);
        (host, sense, audio, telemetry)
    };
    let (owner_host, owner, _owner_audio, owner_telemetry) = start(owner_listener);
    let (other_host, other, _other_audio, _) = start(other_listener);
    assert_ne!(owner.local_addr(), other.local_addr());

    let answer = |to| {
        webhook_at(
            public_addr,
            &public_url,
            "/incoming",
            &[
                ("CallSid", "CA-OUT1"),
                ("Direction", "outbound-api"),
                ("From", "+15550199"),
                ("To", to),
            ],
        )
    };
    place_call(&other_host, "non-owner-call", json!({"to": "+15550142"}));
    let deadline = Instant::now() + WAIT;
    let refused = loop {
        if let Some(Frame::Notification { params, .. }) =
            other_host.recv_method(method::ACTION_RESULT, POLL)
        {
            break Some(params);
        }
        if !placed_calls(&cloud).is_empty() {
            break None;
        }
        assert!(
            Instant::now() < deadline,
            "the non-owner did not refuse or place a call"
        );
    };
    let Some(refused) = refused else {
        let dial_count = placed_calls(&cloud).len();
        let callback = answer("+15550142");
        assert!(
            callback.contains("<Hangup/>") && !callback.contains("<Stream"),
            "{callback}"
        );
        assert!(
            owner_telemetry
                .events()
                .iter()
                .any(|e| e.name == "call_refused"
                    && e.attrs.get("reason") == Some(&json!("outbound_call_not_placed_here")))
        );
        webhook_at(
            other.local_addr().unwrap(),
            &public_url,
            "/call-status",
            &[("CallSid", "CA-OUT1"), ("CallStatus", "completed")],
        );
        other.stop();
        owner.stop();
        public.stop();
        panic!(
            "wrong route: expected zero dials, observed {dial_count}; the owner hung up the answer callback"
        );
    };
    assert_eq!(refused["status"], "error");
    assert_eq!(refused["error"]["code"], code::TERMINAL);
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("nobody was called:"), "{message}");
    assert!(
        message.contains("another agent or another Mac"),
        "{message}"
    );
    assert!(message.contains("ouro connect voice --agent"), "{message}");
    assert!(
        placed_calls(&cloud).is_empty(),
        "the other computer must refuse before asking Twilio to dial"
    );
    println!("wrong route: zero dials; {message}");

    *route.incoming.lock().unwrap() = other_addr;
    assert!(ouro_sense_sdk::SenseHandler::probe(&**owner.handler()).is_ok());
    let asked = json!({"to": "+15550143", "key": "route-retry"});
    let (entered, release) = hold_request(&route.hold);
    place_call(&owner_host, "split-route", asked.clone());
    entered.recv_timeout(WAIT).unwrap();
    place_call_until(
        &owner_host,
        "expired-in-queue",
        json!({"to": "+15550144"}),
        now_ms() + 1000,
    );
    std::thread::sleep(Duration::from_secs(2));
    release.send(()).unwrap();
    let mut results = (0..2)
        .map(|_| {
            frames(&owner_host, &[method::ACTION_RESULT])
                .remove(method::ACTION_RESULT)
                .unwrap()
        })
        .map(|result| (result["request_id"].as_str().unwrap().to_string(), result))
        .collect::<BTreeMap<_, _>>();
    let refused = results.remove("split-route").unwrap();
    assert_eq!(refused["error"]["code"], code::TERMINAL, "{refused}");
    let expired = results.remove("expired-in-queue").unwrap();
    assert_eq!(expired["error"]["code"], code::TERMINAL, "{expired}");
    assert!(
        expired["error"]["message"]
            .as_str()
            .unwrap()
            .contains("expired before dialing"),
        "{expired}"
    );
    assert!(placed_calls(&cloud).is_empty());
    println!(
        "split route: health reaches the owner, but signed callbacks for its caller ID do not; zero dials"
    );
    *route.incoming.lock().unwrap() = owner_addr;

    let (entered, release) = hold_request(&route.hold);
    place_call(&owner_host, "while-paused", asked.clone());
    entered.recv_timeout(WAIT).unwrap();
    ouro_sense_sdk::SenseHandler::pause(&**owner.handler(), true);
    release.send(()).unwrap();
    let paused = &frames(&owner_host, &[method::ACTION_RESULT])[method::ACTION_RESULT];
    assert!(
        paused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("paused")
    );
    assert!(placed_calls(&cloud).is_empty());
    println!("paused during callback check: zero dials");
    ouro_sense_sdk::SenseHandler::pause(&**owner.handler(), false);

    place_call(&owner_host, "owner-call", asked);
    assert!(wait_until(WAIT, || owner
        .handler()
        .dialer()
        .is_ringing("CA-OUT1")));
    let calls = placed_calls(&cloud);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["To"], "+15550143");
    assert_eq!(calls[0]["Url"], format!("{public_url}/incoming"));
    let mut callee = stream_at(owner_addr, &public_url, "CA-OUT1", &answer("+15550143"));
    let connected = frames(&owner_host, &[method::ACTION_RESULT, method::INBOUND]);
    let placed = &connected[method::ACTION_RESULT];
    assert_eq!(placed["status"], "ok");
    assert_eq!(
        placed["result"],
        json!({"call_id": "CA-OUT1", "to": "+15550143", "from": "+15550199", "outcome": "answered"})
    );
    let inbound = &connected[method::INBOUND];
    assert_eq!(inbound["conversation_id"], "CA-OUT1");
    assert_eq!(inbound["transport_meta"]["direction"], "outbound");
    assert_eq!(placed_calls(&cloud).len(), 1);
    println!("correct route: one dial; {}", placed["result"]);

    callee.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    assert!(callee.closed());

    let (entered, release) = hold_request(&route.hold);
    place_call(&owner_host, "while-stopping", json!({"to": "+15550144"}));
    entered.recv_timeout(WAIT).unwrap();
    std::thread::scope(|scope| {
        let stopping = scope.spawn(|| owner.stop());
        let stopped_listening = wait_until(WAIT, || TcpStream::connect(owner_addr).is_err());
        release.send(()).unwrap();
        stopping.join().unwrap();
        assert!(stopped_listening);
    });
    assert_eq!(placed_calls(&cloud).len(), 1);
    println!("stopped during callback check: no additional dial");
    other.stop();
    public.stop();
}

#[test]
fn checking_the_answer_route_does_not_shorten_the_ring_window() {
    let (cloud, cloud_addr) = FakeCloud::start();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = listener.local_addr().unwrap();
    let route = Arc::new(CallbackRoute {
        health: listen,
        incoming: Mutex::new(listen),
        hold: Mutex::new(None),
    });
    let public = HttpListener::start("127.0.0.1:0", 4096, route.clone()).unwrap();
    let public_addr = public.local_addr();
    let public_url = format!("http://{public_addr}");
    cloud.set_voice_url(format!("{public_url}/incoming"));
    let telemetry = Arc::new(MemorySink::default());
    let mut cfg = bridge_config(cloud_addr);
    cfg.talks = true;
    let bridge = Arc::new(TwilioRealtimeBridge::new(cfg, Arc::clone(&telemetry) as _));
    let (host, sense, _audio) = start_sense_at(bridge, telemetry, listener, &public_url);

    let (lookup_entered, release_lookup) = hold_request(&cloud.caller_id_lookup);
    let (probe_entered, release_probe) = hold_request(&route.hold);
    let started = Instant::now();
    place_call(
        &host,
        "slow-route",
        json!({"to": "+15550142", "opening": "Hello!", "follow": true}),
    );
    // Both successful requests stay below their 10-second timeouts, but together they would
    // take more than the old 15-second margin above the provider's 30-second ring window.
    lookup_entered.recv_timeout(WAIT).unwrap();
    place_call(&host, "reuse-slow-route", json!({"to": "+15550142"}));
    std::thread::sleep(Duration::from_millis(8500));
    release_lookup.send(()).unwrap();
    probe_entered.recv_timeout(WAIT).unwrap();
    std::thread::sleep(Duration::from_millis(8500));
    release_probe.send(()).unwrap();
    let dialed_after = Instant::now();
    assert!(wait_until(WAIT, || sense
        .handler()
        .dialer()
        .is_ringing("CA-OUT1")));
    let past_old_deadline = started + OUTCOME_WAIT + Duration::from_secs(1);
    std::thread::sleep(past_old_deadline.saturating_duration_since(Instant::now()));
    assert!(dialed_after.elapsed() < Duration::from_secs(u64::from(RING_SECONDS)));
    assert_eq!(ouro_sense_sdk::SenseHandler::live(&**sense.handler()), 1);
    let twiml = webhook_at(
        public_addr,
        &public_url,
        "/incoming",
        &[
            ("CallSid", "CA-OUT1"),
            ("Direction", "outbound-api"),
            ("From", "+15550199"),
            ("To", "+15550142"),
        ],
    );
    let mut callee = stream_at(listen, &public_url, "CA-OUT1", &twiml);
    for _ in 0..2 {
        let result = &frames(&host, &[method::ACTION_RESULT])[method::ACTION_RESULT];
        assert_eq!(result["result"]["outcome"], "answered", "{result}");
        assert_eq!(result["result"]["talks"], true, "{result}");
    }
    assert_eq!(placed_calls(&cloud).len(), 1);
    callee.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    assert!(callee.closed());
    sense.stop();
    public.stop();
}

#[test]
fn placing_a_call_says_what_is_wrong_when_no_number_answers_here_or_twilio_refuses() {
    let (cloud, cloud_addr) = FakeCloud::start();
    let mut cfg = bridge_config(cloud_addr);
    let bridge = TwilioRealtimeBridge::new(cfg.clone(), Arc::new(NullSink));
    // No number on the account sends its calls to this address.
    let err = bridge
        .place_call(
            "+15550142",
            "https://nowhere.example.test/incoming",
            "https://nowhere.example.test/call-status",
            &mut |_, _| Ok(()),
        )
        .unwrap_err();
    assert_eq!(err.code, code::TERMINAL);
    assert!(
        err.message
            .contains("no number on the Twilio account sends its calls to https://nowhere.example.test/incoming"),
        "{}",
        err.message
    );
    // Twilio refuses the credentials.
    cfg.twilio_auth_token = "wrong".into();
    let refused = TwilioRealtimeBridge::new(cfg, Arc::new(NullSink))
        .place_call(
            "+15550142",
            &format!("{BASE_URL}/incoming"),
            "x",
            &mut |_, _| Ok(()),
        )
        .unwrap_err();
    assert!(refused.message.contains("HTTP 401"), "{}", refused.message);
    assert!(placed_calls(&cloud).is_empty());
    // Without a live media plane there is nothing to dial with.
    let none = UnconfiguredCallControl::default()
        .place_call("+15550142", "a", "b", &mut |_, _| Ok(()))
        .unwrap_err();
    assert_eq!(none.data.unwrap()["reason"], "no_live_media_actuator");
}

/// What the NIST time line sounds like after each announcement, as recorded on a real call: an
/// 820 ms tone, then a 40 ms tick every second. OpenAI's speech detection stays silent on it.
fn time_line_noise() -> Vec<Vec<u8>> {
    let loud = |frames| voiced_frames(frames, 25_000.0);
    let quiet = |frames| vec![vec![0xff; 160]; frames];
    let mut noise = [loud(41), quiet(9)].concat();
    for _ in 0..3 {
        noise.extend([loud(2), quiet(48)].concat());
    }
    noise
}

#[test]
fn a_noisy_line_never_stops_or_holds_a_reply_but_a_talking_caller_does() {
    let (cloud, cloud_addr) = FakeCloud::start();
    let telemetry = Arc::new(MemorySink::default());
    let bridge = Arc::new(TwilioRealtimeBridge::new(
        bridge_config(cloud_addr),
        Arc::clone(&telemetry) as _,
    ));
    let (host, sense, _audio) = start_sense(bridge, Arc::clone(&telemetry));
    let mut caller = dial_in(sense.local_addr().unwrap(), "CA-NOISE");
    assert_eq!(inbound_text(&host), "[call connected]");
    let make_noise = |caller: &mut TwilioPeer| {
        for frame in time_line_noise() {
            caller.media(&frame);
        }
        // The key press follows the noise, so once the host has it the noise was handled.
        caller.send(&json!({"event": "dtmf", "streamSid": "MZ1", "dtmf": {"digit": "2"}}));
        assert_eq!(inbound_text(&host), "[DTMF 2]");
    };
    let say = |key: &str, id: u64| {
        let reply = outbound(&host, "CA-NOISE", key, "Hello there.");
        assert!(host.push(method::OUTBOUND, &reply, Some(id)));
        recv_response(&host, id, WAIT)
    };
    let logged = |name: &str, attr: &str| -> Vec<Value> {
        let mut events = telemetry.events();
        events.retain(|e| e.name == name);
        events.iter().map(|e| json!(e.attrs[attr])).collect()
    };

    // Noise before a reply doesn't hold it, and noise under it doesn't stop it.
    make_noise(&mut caller);
    say("one", 1).expect("noise must not hold the reply");
    assert!(caller.hear_until(|h| heard_mark(h, "resp:one")));
    make_noise(&mut caller);
    caller.hear_within(Duration::from_millis(200), |_| false);
    assert!(of_event(&caller.heard, "clear").is_empty());
    assert!(cloud.frames_of("response.cancel").is_empty());
    caller.acknowledge_mark(&host);

    // A caller who talks stops the reply at once, and the log says so.
    say("two", 2).unwrap();
    assert!(caller.hear_until(|h| heard_mark(h, "resp:two")));
    let started = |item: &str| json!({"type": "input_audio_buffer.speech_started", "item_id": item, "audio_start_ms": 2804});
    let transcribed = |item: &str, text: &str| {
        json!({"type": "conversation.item.input_audio_transcription.completed",
            "item_id": item, "transcript": text})
    };
    cloud.push(started("item-1"));
    assert!(caller.hear_until(|h| !of_event(h, "clear").is_empty()));
    assert!(host.recv_method(method::BARGE_IN, WAIT).is_some());
    assert_eq!(logged("reply_stopped", "response_id"), ["resp:two"]);
    assert_eq!(logged("reply_stopped", "by"), ["caller_speech"]);
    // It also says which sound that was: the model's item, and where in the audio it began.
    assert_eq!(logged("caller_speech", "item_id"), ["item-1"]);
    assert_eq!(logged("caller_speech", "audio_start_ms"), [json!(2804)]);

    // They are on their next sentence when the first is transcribed: the floor is still theirs.
    cloud.push(started("item-2"));
    cloud.push(transcribed("item-1", "Hang on."));
    assert_eq!(inbound_text(&host), "Hang on.");
    let held = say("three", 3).unwrap_err();
    assert!(
        held.message.contains("caller_has_floor"),
        "{}",
        held.message
    );
    assert_eq!(logged("reply_held", "reason"), ["caller_has_floor"]);
    cloud.push(transcribed("item-2", "Go on."));
    assert_eq!(inbound_text(&host), "Go on.");

    // Speech the model never gets to transcribe, because its link dropped, holds nothing.
    say("four", 4).unwrap();
    cloud.push(started("item-3"));
    assert!(host.recv_method(method::BARGE_IN, WAIT).is_some());
    cloud.drop_now.store(true, Ordering::SeqCst);
    assert!(wait_until(WAIT, || telemetry
        .names()
        .iter()
        .any(|n| n == "model_link_restored")));
    let heard_before = caller.heard.len();
    say("five", 5).expect("the lost speech must not hold the reply");
    assert!(caller.hear_until(|h| heard_mark(&h[heard_before..], "resp:five")));
    caller.acknowledge_mark(&host);

    // Last words over the noise are heard to the end, and only then does the line drop.
    let hung_up = || {
        cloud
            .rest_calls()
            .iter()
            .any(|(_, path, _)| path.ends_with("/Calls/CA-NOISE.json"))
    };
    let end = std::thread::scope(|scope| {
        let end = scope.spawn(|| {
            act(
                &host,
                "end",
                ActionName::VoiceEndCall,
                json!({"call_id": "CA-NOISE", "last_words": "Goodbye.", "reason": "done"}),
            )
        });
        let heard_before = caller.heard.len();
        assert!(caller.hear_until(|h| !of_event(&h[heard_before..], "mark").is_empty()));
        for frame in time_line_noise() {
            caller.media(&frame);
        }
        assert!(!hung_up());
        let mark = caller.heard.last().unwrap().clone();
        caller.send(&mark);
        end.join().unwrap()
    });
    assert_eq!(end["status"], "ok", "{end}");
    assert!(hung_up());
    sense.stop();
}

/// A time-station call: a hum on the line, our own voice coming back faintly 0.4 s after Twilio
/// plays it, and Twilio a fifth of a second away. The model must not be handed our voice as the
/// caller's, from its first word on, and must still be handed a caller who talks over it.
#[test]
fn our_own_echo_never_reaches_the_model_and_a_caller_talking_over_it_does() {
    const HUM: f64 = 500.0;
    const OURS: f64 = 1_000.0;
    const CALLER: f64 = 1_500.0;
    let tone = |hz: f64, loud: f64, sample: usize| {
        loud * (std::f64::consts::TAU * hz * sample as f64 / 8_000.0).sin()
    };
    // How loud `hz` is in what the model heard during the line's frames `from..to`.
    let level = |heard: &[u8], hz: f64, from: usize, to: usize| {
        let part = &heard[from * 160 + LAG..to * 160 + LAG];
        let sum = |wave: fn(f64) -> f64| -> f64 {
            let at = |i: usize| wave(std::f64::consts::TAU * hz * i as f64 / 8_000.0);
            part.iter()
                .enumerate()
                .map(|(i, &b)| f64::from(mulaw_to_pcm16(b)) * at(i))
                .sum()
        };
        2.0 * sum(f64::sin).hypot(sum(f64::cos)) / part.len() as f64
    };

    let (cloud, cloud_addr) = FakeCloud::start();
    let telemetry = Arc::new(MemorySink::default());
    let bridge = Arc::new(TwilioRealtimeBridge::new(
        bridge_config(cloud_addr),
        Arc::clone(&telemetry) as _,
    ));
    let (host, sense, _audio) = start_sense(bridge, Arc::clone(&telemetry));
    let mut caller = dial_in(sense.local_addr().unwrap(), "CA-ECHO");
    assert_eq!(inbound_text(&host), "[call connected]");

    // We talk for a second from frame 50 of the line, so our echo is on frames 70 to 120.
    // The caller talks over it on frames 95 to 105.
    let line = |frame: usize| -> Vec<u8> {
        (frame * 160..(frame + 1) * 160)
            .map(|i| {
                let mut sound = tone(HUM, 2_000.0, i);
                if (70..120).contains(&frame) {
                    sound += tone(OURS, 1_000.0, i);
                }
                if (95..105).contains(&frame) {
                    sound += tone(CALLER, 2_000.0, i);
                }
                pcm16_to_mulaw(sound as i16)
            })
            .collect()
    };
    let appended = |n: usize| {
        wait_until(WAIT, || {
            cloud.frames_of("input_audio_buffer.append").len() == n
        })
    };
    for frame in 0..40 {
        caller.media(&line(frame));
    }
    assert!(appended(40));

    cloud.hold_next_reply.store(true, Ordering::SeqCst);
    let reply = outbound(&host, "CA-ECHO", "echoed", "Hello there.");
    assert!(host.push(method::OUTBOUND, &reply, Some(1)));
    assert!(recv_response(&host, 1, WAIT).is_ok());
    assert!(caller.hear_until(|h| !of_event(h, "mark").is_empty()));
    let ours: Vec<u8> = (0..49 * 160)
        .map(|i| pcm16_to_mulaw(tone(OURS, 8_000.0, i) as i16))
        .collect();
    cloud.push(
        json!({"type": "response.output_audio.delta", "response_id": "rt-1",
        "delta": STANDARD.encode(ours)}),
    );
    assert!(caller.hear_until(|h| of_event(h, "media").len() == 3));
    let trip = of_event(&caller.heard, "mark")[0].clone();
    assert!(
        trip["mark"]["name"]
            .as_str()
            .unwrap()
            .starts_with(TRIP_MARK)
    );

    // Twilio returns the mark once it has played the reply's first 20 ms.
    for frame in 40..130 {
        if frame == 51 {
            caller.send(&trip);
        }
        caller.media(&line(frame));
    }
    assert!(appended(130));
    let events = telemetry.events();
    let timed = events.iter().find(|e| e.name == "audio_trip").unwrap();
    assert_eq!(timed.attrs["ms"], 200);
    let heard = cloud.heard();
    let echo = level(&heard, OURS, 70, 94);
    assert!(echo < 100.0, "our echo reached the model at {echo:.0}");
    let person = level(&heard, CALLER, 96, 104);
    assert!(
        person > 1_800.0,
        "the caller was turned down to {person:.0}"
    );
    let hum = level(&heard, HUM, 70, 94);
    assert!(
        (1_800.0..2_200.0).contains(&hum),
        "the line changed: {hum:.0}"
    );
    sense.stop();
}

const OPENING: &str = "Hi, this is Robin. Do you have a table for two tonight?";

/// A phone line whose replies a speech model reads, and who it says it is.
fn phone_line() -> (Arc<FakeCloud>, MockHost, VoiceSense, tempfile::TempDir) {
    phone_line_with(|_| {})
}

fn phone_line_with(
    change: impl FnOnce(&mut BridgeConfig),
) -> (Arc<FakeCloud>, MockHost, VoiceSense, tempfile::TempDir) {
    phone_line_that_waits(None, change)
}

fn phone_line_that_waits(
    line_wait: Option<Duration>,
    change: impl FnOnce(&mut BridgeConfig),
) -> (Arc<FakeCloud>, MockHost, VoiceSense, tempfile::TempDir) {
    phone_line_to(true, line_wait, change)
}

/// With `acks`, the host acknowledges every message at once.
fn phone_line_to(
    acks: bool,
    line_wait: Option<Duration>,
    change: impl FnOnce(&mut BridgeConfig),
) -> (Arc<FakeCloud>, MockHost, VoiceSense, tempfile::TempDir) {
    let (line, _) = phone_line_and_connector(acks, line_wait, change);
    line
}

type PhoneLine = (Arc<FakeCloud>, MockHost, VoiceSense, tempfile::TempDir);

/// Also gives what the sense connects with, to turn it away.
fn phone_line_and_connector(
    acks: bool,
    line_wait: Option<Duration>,
    change: impl FnOnce(&mut BridgeConfig),
) -> (PhoneLine, MockConnector) {
    let (cloud, addr) = FakeCloud::start();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let listen_addr = listener.local_addr().unwrap();
    let public_url = format!("http://{listen_addr}");
    cloud.set_voice_url(format!("{public_url}/incoming"));
    let telemetry = Arc::new(MemorySink::default());
    let mut bridge = bridge_config(addr);
    bridge.on_azure(&format!("http://{addr}"));
    bridge.realtime_model = "rt".into();
    bridge.speech_model = Some("tts".into());
    change(&mut bridge);
    let bridge = Arc::new(TwilioRealtimeBridge::new(
        bridge,
        Arc::clone(&telemetry) as _,
    ));
    let audio = tempfile::tempdir().unwrap();
    let mut cfg = VoiceConfig::new(
        "night-desk",
        &listen_addr.to_string(),
        &public_url,
        TWILIO_TOKEN,
        audio.path().to_path_buf(),
    );
    cfg.greeting = Some(greeting(&cfg.agent_id));
    cfg.line_wait = line_wait.unwrap_or(cfg.line_wait);
    let (host, connector) = MockHost::new("tok-voice", Limits::default(), acks);
    let ours = Arc::new(connector.share());
    let sense = VoiceSense::start_on(listener, cfg, "tok-voice", ours, bridge, telemetry).unwrap();
    assert!(sense.client().wait_connected(WAIT));
    ((cloud, host, sense, audio), connector)
}

/// The agent calls someone with [`OPENING`], and they pick up.
fn they_pick_up(host: &MockHost, sense: &VoiceSense) -> TwilioPeer {
    let asked = json!({"to": "+15550142", "purpose": "to book dinner", "opening": OPENING});
    they_pick_up_when_asked(host, sense, asked).0
}

fn they_pick_up_when_asked(
    host: &MockHost,
    sense: &VoiceSense,
    asked: Value,
) -> (TwilioPeer, Value) {
    let listen = sense.local_addr().unwrap();
    let public_url = format!("http://{listen}");
    place_call(host, "place", asked);
    let ringing = || sense.handler().dialer().is_ringing("CA-OUT1");
    assert!(wait_until(WAIT, ringing));
    let answered = [("CallSid", "CA-OUT1"), ("Direction", "outbound-api")];
    let twiml = webhook_at(listen, &public_url, "/incoming", &answered);
    let callee = stream_at(listen, &public_url, "CA-OUT1", &twiml);
    let placed = frames(host, &[method::ACTION_RESULT]).remove(method::ACTION_RESULT);
    (callee, placed.unwrap()["result"].clone())
}

impl FakeCloud {
    fn starts_talking(&self, item: &str) {
        self.push(json!({"type": "input_audio_buffer.speech_started", "item_id": item}));
    }

    fn stops_talking(&self, item: &str) {
        self.push(json!({"type": "input_audio_buffer.speech_stopped", "item_id": item}));
    }

    fn writes_down(&self, item: &str, words: &str) {
        self.push(
            json!({"type": "conversation.item.input_audio_transcription.completed",
            "item_id": item, "transcript": words}),
        );
    }

    /// Until everything asked of the speech model has been read ahead.
    fn has_read(&self, times: usize) {
        assert!(wait_until(WAIT, || self.speech.lock().unwrap().len() >= times));
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether the person on the line has heard the agent, `within` this long.
fn hears_us(peer: &mut TwilioPeer, within: Duration) -> Option<Duration> {
    let since = Instant::now();
    peer.hear_within(within, |h| played(h) > 0)
        .then(|| since.elapsed())
}

/// Twilio has played all it was sent.
fn hears_it_out(peer: &mut TwilioPeer, mark: &str) {
    assert!(peer.hear_until(|h| heard_mark(h, mark)));
    peer.send(&json!({"event": "mark", "streamSid": "MZ1", "mark": {"name": mark}}));
    peer.is_read();
}

fn no_inbound(host: &MockHost, within: Duration) {
    assert!(
        host.recv_method(method::INBOUND, within).is_none(),
        "a turn started before they had answered"
    );
}

fn texts(host: &MockHost) -> (Value, Vec<String>) {
    let Some(Frame::Request { params, .. }) = host.recv_method(method::INBOUND, WAIT) else {
        panic!("no inbound");
    };
    let blocks = params["content_blocks"].as_array().unwrap().iter();
    let texts = blocks.map(|b| b["text"].as_str().unwrap().to_string());
    let texts = texts.collect();
    (params, texts)
}

/// A real call: they greeted, heard nothing while a turn got ready, said "Hello?" and hung up 10
/// seconds in, as the agent's first words arrived.
#[test]
fn whoever_picks_up_hears_the_agent_as_soon_as_they_have_said_hello() {
    let (cloud, host, sense, _audio) = phone_line();
    let mut callee = they_pick_up(&host, &sense);
    cloud.has_read(3);
    cloud.starts_talking("hello");
    assert_eq!(hears_us(&mut callee, Duration::from_millis(1_700)), None);
    cloud.stops_talking("hello");
    let first_sound = hears_us(&mut callee, Duration::from_secs(4));
    println!("first sound {first_sound:?} after their hello");
    // The model takes half a second to hear that they stopped, so this leaves them waiting 1.5 s.
    assert!(
        first_sound.is_some_and(|after| after < Duration::from_secs(1)),
        "they heard nothing and hung up: {first_sound:?}"
    );
    cloud.writes_down("hello", "Good evening, the Harbour Cafe.");
    hears_it_out(&mut callee, "open:CA-OUT1");
    no_inbound(&host, Duration::from_millis(300));

    // The turn starts with their answer, and knows all that came before it.
    cloud.starts_talking("yes");
    cloud.stops_talking("yes");
    cloud.writes_down("yes", "Yes, at eight.");
    let (inbound, said) = texts(&host);
    let note = format!(
        "[call connected: you called +15550142 and they picked up. They said: \"Good evening, the Harbour Cafe.\" You've said: \"{OPENING}\" Go on from what they say. Anyone new who comes on after a menu, a hold or a transfer hasn't heard you: start with \"Hi, I'm [name]'s digital assistant\", with the name of the person you work for. You called to: to book dinner]"
    );
    assert_eq!(said, [note.as_str(), "Yes, at eight."]);
    assert_eq!(inbound["idempotency_key"], "voice:tx:CA-OUT1:yes");
    assert_eq!(inbound["transport_meta"]["admitted"], true);
    assert_eq!(inbound["transport_meta"]["direction"], "outbound");
    assert_eq!(inbound["transport_meta"]["item_id"], "yes");
    no_inbound(&host, Duration::from_millis(300));

    // From here a call goes on as any other.
    let reply = outbound(&host, "CA-OUT1", "eight", "Eight is great.");
    assert!(host.push(method::OUTBOUND, &reply, Some(1)));
    assert!(recv_response(&host, 1, WAIT).is_ok());
    hears_it_out(&mut callee, "resp:eight");
    cloud.starts_talking("name");
    cloud.stops_talking("name");
    cloud.writes_down("name", "What name?");
    assert_eq!(texts(&host).1, ["What name?"]);
    sense.stop();
}

#[test]
fn a_pause_refuses_new_dials_but_not_incoming_or_already_ringing_calls() {
    use ouro_sense_sdk::SenseHandler;

    let (cloud, host, sense, _audio) = phone_line();
    sense.handler().pause(true);
    let refused = act(
        &host,
        "paused",
        ActionName::VoicePlaceCall,
        json!({"to": "+15550142", "key": "paused"}),
    );
    assert_eq!(refused["status"], "error");
    assert_eq!(refused["error"]["code"], code::TERMINAL);
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("resume")
    );
    assert!(placed_calls(&cloud).is_empty());

    let listen = sense.local_addr().unwrap();
    let public_url = format!("http://{listen}");
    let mut caller = dial_in_at(listen, &public_url, "CA-IN");
    hears_it_out(&mut caller, "open:CA-IN");
    assert_eq!(
        cloud.speech.lock().unwrap()[0]["input"],
        greeting("night-desk")
    );
    assert!(texts(&host).1[0].contains("Hi, this is Night Desk."));
    assert!(host.push(
        method::OUTBOUND,
        &outbound(&host, "CA-IN", "answer", "Yes, I'm here."),
        Some(1),
    ));
    assert!(recv_response(&host, 1, WAIT).is_ok());
    hears_it_out(&mut caller, "resp:answer");
    assert_eq!(cloud.speech.lock().unwrap()[1]["input"], "Yes, I'm here.");

    sense.handler().pause(false);
    let args = json!({"to": "+15550142", "key": "after-resume", "opening": "Hello."});
    place_call(&host, "resumed", args.clone());
    assert!(wait_until(WAIT, || sense
        .handler()
        .dialer()
        .is_ringing("CA-OUT1")));
    sense.handler().pause(true);
    place_call(&host, "same-call", args);
    let twiml = webhook_at(
        listen,
        &public_url,
        "/incoming",
        &[("CallSid", "CA-OUT1"), ("Direction", "outbound-api")],
    );
    let mut callee = stream_at(listen, &public_url, "CA-OUT1", &twiml);
    for _ in 0..2 {
        let result = frames(&host, &[method::ACTION_RESULT])
            .remove(method::ACTION_RESULT)
            .unwrap();
        assert_eq!(result["status"], "ok");
        assert_eq!(result["result"]["outcome"], "answered");
    }
    assert_eq!(placed_calls(&cloud).len(), 1);
    hears_it_out(&mut callee, "open:CA-OUT1");
    sense.stop();
}

#[test]
fn a_caller_hears_who_answered_at_once() {
    let (cloud, host, sense, _audio) = phone_line();
    cloud.has_read(1);
    let listen = sense.local_addr().unwrap();
    let mut caller = dial_in_local(listen, "CA-IN");
    let first_sound = hears_us(&mut caller, Duration::from_secs(2));
    println!("first sound {first_sound:?} after the call connected");
    assert!(first_sound.is_some_and(|after| after < Duration::from_secs(1)));
    assert_eq!(
        cloud.speech.lock().unwrap()[0]["input"],
        "Hi, this is Night Desk."
    );
    // Talking over a greeting is an answer to it, and doesn't stop it.
    cloud.starts_talking("over");
    cloud.stops_talking("over");
    cloud.writes_down("over", "Oh hi, it's Sam.");
    no_inbound(&host, Duration::from_millis(300));
    hears_it_out(&mut caller, "open:CA-IN");
    assert_eq!(
        texts(&host).1,
        [
            "[call connected. You've said: \"Hi, this is Night Desk.\" Go on from what they say.]",
            "Oh hi, it's Sam."
        ]
    );
    assert!(of_event(&caller.heard, "clear").is_empty());
    sense.stop();
}

#[test]
fn someone_who_says_nothing_hears_the_agent_and_the_agent_hears_of_it() {
    let (cloud, host, sense, _audio) = phone_line();
    let mut callee = they_pick_up(&host, &sense);
    cloud.has_read(3);
    let first_sound = hears_us(&mut callee, Duration::from_secs(4)).unwrap();
    println!("first sound {first_sound:?} after a silent answer");
    assert!(first_sound < Duration::from_secs(2), "{first_sound:?}");
    hears_it_out(&mut callee, "open:CA-OUT1");
    no_inbound(&host, Duration::from_secs(5));
    let (inbound, said) = texts(&host);
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("They've said nothing since."), "{said:?}");
    assert_eq!(inbound["idempotency_key"], "voice:connected:CA-OUT1");
    sense.stop();
}

#[test]
fn a_pause_in_a_greeting_does_not_start_the_opening() {
    let (cloud, host, sense, _audio) = phone_line();
    let mut callee = they_pick_up(&host, &sense);
    cloud.has_read(3);
    cloud.starts_talking("one");
    cloud.stops_talking("one");
    std::thread::sleep(Duration::from_millis(100));
    cloud.starts_talking("two");
    assert_eq!(hears_us(&mut callee, Duration::from_secs(1)), None);
    cloud.writes_down("one", "The Harbour Cafe.");
    cloud.stops_talking("two");
    assert!(hears_us(&mut callee, Duration::from_secs(1)).is_some());
    cloud.writes_down("two", "How can I help?");
    hears_it_out(&mut callee, "open:CA-OUT1");
    // Still talking as it ends: a reply waits for them.
    cloud.starts_talking("answer");
    cloud.writes_down("answer", "We do.");
    let said = texts(&host).1;
    assert!(
        said[0].contains("They said: \"The Harbour Cafe. How can I help?\""),
        "{said:?}"
    );
    assert_eq!(said[1], "We do.");
    sense.stop();
}

#[test]
fn an_opening_that_is_not_ready_is_said_all_the_same() {
    let (cloud, host, sense, _audio) = phone_line();
    cloud.has_read(1);
    // Reading it ahead fails for good; the call then asks again.
    let outages = std::iter::repeat_with(|| Said::Outage).take(3);
    cloud.speech_answers.lock().unwrap().extend(outages);
    let mut callee = they_pick_up(&host, &sense);
    assert!(hears_us(&mut callee, WAIT).is_some());
    hears_it_out(&mut callee, "open:CA-OUT1");
    cloud.starts_talking("yes");
    cloud.writes_down("yes", "Yes?");
    assert_eq!(texts(&host).1[1], "Yes?");
    sense.stop();
}

#[test]
fn an_opening_nobody_heard_is_the_agents_to_say() {
    let (cloud, host, sense, _audio) = phone_line();
    cloud.has_read(1);
    let silence = std::iter::repeat_with(|| Said::Silence).take(12);
    cloud.speech_answers.lock().unwrap().extend(silence);
    let mut callee = they_pick_up(&host, &sense);
    hears_it_out(&mut callee, "cut:open:CA-OUT1");
    let (_, said) = texts(&host);
    assert!(
        said[0].contains("They haven't heard all of your opening") && said[0].contains("Speak now"),
        "{said:?}"
    );
    sense.stop();
}

/// Words said over the opening by someone who then hangs up still reach the agent.
#[test]
fn whoever_hangs_up_on_the_opening_is_heard() {
    let (cloud, host, sense, _audio) = phone_line();
    let mut callee = they_pick_up(&host, &sense);
    cloud.has_read(3);
    assert!(hears_us(&mut callee, WAIT).is_some());
    cloud.starts_talking("no");
    cloud.stops_talking("no");
    cloud.writes_down("no", "Not interested.");
    no_inbound(&host, Duration::from_millis(300));
    callee.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    let (_, said) = texts(&host);
    assert!(said[0].contains("They've hung up"), "{said:?}");
    assert_eq!(said[1], "Not interested.");
    assert!(callee.closed());
    sense.stop();
}

/// The model's link drops in the middle of their hello, and its next session never says that they
/// stopped.
#[test]
fn a_dropped_model_link_does_not_keep_the_opening_back() {
    let (cloud, host, sense, _audio) = phone_line();
    let mut callee = they_pick_up(&host, &sense);
    cloud.has_read(3);
    cloud.starts_talking("hel");
    assert_eq!(hears_us(&mut callee, Duration::from_millis(1_700)), None);
    cloud.drop_now.store(true, Ordering::SeqCst);
    assert!(hears_us(&mut callee, WAIT).is_some());
    sense.stop();
}

#[test]
fn an_answer_that_could_not_be_made_out_is_the_agents_to_ask_for_again() {
    let (cloud, host, sense, _audio) = phone_line();
    let mut callee = they_pick_up(&host, &sense);
    cloud.has_read(3);
    let garbled = |item: &str| {
        cloud.starts_talking(item);
        cloud.stops_talking(item);
        cloud.push(
            json!({"type": "conversation.item.input_audio_transcription.failed",
            "item_id": item}),
        );
    };
    // Their hello needn't be understood.
    garbled("hello");
    assert!(hears_us(&mut callee, WAIT).is_some());
    garbled("answer");
    hears_it_out(&mut callee, "open:CA-OUT1");
    let (_, said) = texts(&host);
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("it couldn't be made out"), "{said:?}");
    sense.stop();
}

/// The frames a call the model holds is made of, as the model sends and gets them.
impl FakeCloud {
    /// The model says `text`, a second for each byte in `seconds`, as its response `id`.
    fn says(&self, id: &str, text: &str, seconds: usize) {
        self.push(json!({"type": "response.created", "response": {"id": id}}));
        self.push(
            json!({"type": "response.output_audio.delta", "response_id": id,
            "item_id": format!("item-{id}"), "content_index": 0,
            "delta": STANDARD.encode(vec![1u8; seconds * 8_000])}),
        );
        self.push(
            json!({"type": "response.output_audio_transcript.done", "response_id": id,
            "item_id": format!("item-{id}"), "content_index": 0, "transcript": text}),
        );
    }

    /// The model calls the tool `name` as the last thing in its response `id`.
    fn calls(&self, id: &str, name: &str, args: &str) {
        self.push(
            json!({"type": "response.function_call_arguments.done", "response_id": id,
            "name": name, "call_id": format!("call-{id}"), "arguments": args}),
        );
    }

    fn done(&self, id: &str, status: &str) {
        self.push(json!({"type": "response.done", "response": {"id": id, "status": status}}));
    }

    fn they_say(&self, item: &str, words: &str) {
        self.starts_talking(item);
        self.stops_talking(item);
        self.writes_down(item, words);
    }

    /// What the model was told as conversation items, once there are `count`.
    fn told(&self, count: usize) -> Vec<Value> {
        let items = || self.frames_of("conversation.item.create");
        assert!(wait_until(WAIT, || items().len() >= count), "{:?}", items());
        let mut told: Vec<Value> = items().iter().map(|f| f["item"].clone()).collect();
        for item in &mut told {
            item.as_object_mut().unwrap().remove("id");
        }
        told
    }
}

fn a_line_that_talks() -> (Arc<FakeCloud>, MockHost, VoiceSense, tempfile::TempDir) {
    phone_line_with(|bridge| bridge.talks = true)
}

const FOLLOWED: &str = "CA-OUT1";

/// They pick up a call the model may hold, and have heard the opening.
fn the_model_holds_the_call(cloud: &FakeCloud, host: &MockHost, sense: &VoiceSense) -> TwilioPeer {
    let asked = json!({"to": "+15550142", "purpose": "to book dinner for two, at eight or nine",
        "opening": OPENING, "follow": true});
    let (mut callee, placed) = they_pick_up_when_asked(host, sense, asked);
    assert_eq!(placed["talks"], true, "{placed}");
    cloud.they_say("hello", "Harbour Cafe.");
    hears_it_out(&mut callee, "open:CA-OUT1");
    assert!(wait_until(WAIT, || cloud.frames_of("session.update").len() == 2));
    callee
}

/// What the agent hears of the call, having given `answer`. It asks again while there is none, as
/// the daemon does.
fn news(host: &MockHost, answer: Value) -> Value {
    let mut news = follow(host, json!({"call_id": FOLLOWED, "answer": answer}));
    while news["news"] == "none" {
        news = follow(host, json!({"call_id": FOLLOWED}));
    }
    news
}

fn follow(host: &MockHost, args: Value) -> Value {
    static ASKED: AtomicUsize = AtomicUsize::new(0);
    let id = format!("follow-{}", ASKED.fetch_add(1, Ordering::SeqCst));
    let done = act(host, &id, ActionName::VoiceFollow, args);
    assert_eq!(done["status"], "ok", "{done}");
    done["result"].clone()
}

fn nothing_reached_the_host(sense: &VoiceSense) {
    assert_eq!(sense.client().counters().get("inbound_sent"), None);
}

#[test]
fn the_model_is_told_to_keep_a_voicemail_several_people_hear_short() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let asked = json!({"to": "+15550142", "purpose": "to book dinner", "opening": OPENING,
        "follow": true, "shared": true});
    let (_callee, _) = they_pick_up_when_asked(&host, &sense, asked);
    assert!(wait_until(WAIT, || !cloud
        .frames_of("session.update")
        .is_empty()));
    let sessions = cloud.frames_of("session.update");
    let brief = sessions[0]["session"]["instructions"].as_str().unwrap();
    assert!(brief.contains("not a word about why you rang"), "{brief}");
    assert!(
        brief.contains("Leave out a name you may not say"),
        "{brief}"
    );
    assert!(!brief.contains("A voicemail says only"), "{brief}");
}

#[test]
fn after_the_opening_the_model_answers_by_itself() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut callee = the_model_holds_the_call(&cloud, &host, &sense);
    let sessions = cloud.frames_of("session.update");
    let first = &sessions[0]["session"];
    let brief = first["instructions"].as_str().unwrap();
    for part in [
        "You are Night Desk",
        "+15550142",
        OPENING,
        "at eight or nine",
        "each new person starts with \"Hi, I'm [their name]'s digital assistant,\"",
        "who you work for and may say it, or else \"Hi, I'm a digital assistant,\"",
        "If you're told not to say, tell them politely that you can't.",
        "give the name and nothing else about them",
        "say you haven't been told",
        "If asked, you're an AI assistant.",
        "the one you rang is theirs",
    ] {
        assert!(brief.contains(part), "no {part:?} in {brief}");
    }
    // Told only that there is such a person, it made up who: "calling for my client".
    assert!(!brief.contains("the person you work for"), "{brief}");
    let tools = first["tools"].as_array().unwrap().iter();
    let tools: Vec<_> = tools.map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(tools, ["ask", "hang_up", "press_keys", "stay_quiet"]);
    // It answers nobody until the opening is over.
    let answers = |s: &Value| s["session"]["audio"]["input"]["turn_detection"].clone();
    assert_eq!(answers(&sessions[0])["create_response"], false);
    assert_eq!(answers(&sessions[1])["create_response"], true);
    assert_eq!(answers(&sessions[1])["interrupt_response"], true);
    let told = cloud.told(1);
    assert_eq!(told[0]["role"], "assistant");
    assert_eq!(told[0]["content"][0]["text"], OPENING);

    let before = played(&callee.heard);
    cloud.they_say("yes", "Yes, at eight or nine?");
    cloud.says("r1", "Eight, please.", 1);
    cloud.done("r1", "completed");
    hears_it_out(&mut callee, "talk:r1");
    assert_eq!(played(&callee.heard) - before, 8_000);
    // Nobody asked for that answer, and the agent isn't disturbed by it.
    assert!(cloud.frames_of("response.create").is_empty());
    std::thread::sleep(Duration::from_millis(200));
    nothing_reached_the_host(&sense);
    sense.stop();
}

impl FakeCloud {
    /// They say `item` for longer than anyone says hello, and the model says `who` that was.
    fn is_heard_as(&self, item: &str, who: &str) {
        self.starts_talking(item);
        // A sentence, where "Hello?" is over by then.
        std::thread::sleep(Duration::from_millis(1_600));
        self.stops_talking(item);
        assert!(wait_until(WAIT, || !self
            .frames_of("response.create")
            .is_empty()));
        let asked = self.frames_of("response.create").remove(0);
        assert_eq!(asked["response"]["conversation"], "none");
        let metadata = asked["response"]["metadata"].clone();
        for kind in ["response.created", "response.done"] {
            self.push(json!({"type": kind, "response": {"id": "look", "status": "completed",
                "metadata": metadata, "output": [{"content": [{"type": "output_text", "text": who}]}]}}));
        }
    }
}

#[test]
fn a_recording_gets_no_opening_and_the_keys_the_model_presses() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let asked = json!({"to": "+15550142", "opening": OPENING, "follow": true});
    let (mut callee, _) = they_pick_up_when_asked(&host, &sense, asked);
    cloud.has_read(3);
    cloud.is_heard_as("menu", "RECORDING");
    cloud.writes_down("menu", "For the front desk, press 5.");
    assert!(wait_until(WAIT, || cloud.frames_of("session.update").len() == 2));
    assert_eq!(hears_us(&mut callee, Duration::from_millis(1_500)), None);
    cloud.calls("r1", "press_keys", r#"{"keys": "5"}"#);
    assert!(hears_us(&mut callee, WAIT).is_some());
    let outputs = || cloud.frames_of("conversation.item.create");
    assert!(wait_until(WAIT, || !outputs().is_empty()));
    callee.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    let over = news(&host, Value::Null);
    let said = json!(["They: For the front desk, press 5.", "You: [pressed 5]"]);
    assert_eq!(over["said"], said);
    sense.stop();
}

#[test]
fn a_person_who_says_a_whole_sentence_hears_the_opening() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let asked = json!({"to": "+15550142", "opening": OPENING, "follow": true});
    let (mut callee, _) = they_pick_up_when_asked(&host, &sense, asked);
    cloud.has_read(3);
    cloud.is_heard_as("hello", "PERSON");
    assert!(hears_us(&mut callee, WAIT).is_some());
    hears_it_out(&mut callee, "open:CA-OUT1");
    sense.stop();
}

/// Their answer over the opening is one the model never got to give a reply to.
#[test]
fn an_answer_over_the_opening_is_answered() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let asked = json!({"to": "+15550142", "opening": OPENING, "follow": true});
    let (mut callee, _) = they_pick_up_when_asked(&host, &sense, asked);
    cloud.has_read(3);
    assert!(hears_us(&mut callee, WAIT).is_some());
    cloud.they_say("yes", "Yes, we do.");
    std::thread::sleep(Duration::from_millis(200));
    assert!(cloud.frames_of("response.create").is_empty());
    hears_it_out(&mut callee, "open:CA-OUT1");
    asked_at_once(&cloud, 1);
    sense.stop();
}

#[test]
fn a_question_reaches_the_agent_and_its_answer_the_model() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut callee = the_model_holds_the_call(&cloud, &host, &sense);
    cloud.they_say("name", "What name is it?");
    cloud.says("r1", "One moment, let me check.", 1);
    cloud.calls("r1", "ask", r#"{"question": "What name is it for?"}"#);
    let asks = news(&host, Value::Null);
    assert_eq!(asks["news"], "asks");
    assert_eq!(asks["question"]["text"], "What name is it for?");
    let opening = format!("You: {OPENING}");
    assert_eq!(
        asks["said"],
        json!([
            "They: Harbour Cafe.",
            opening,
            "They: What name is it?",
            "You: One moment, let me check."
        ])
    );

    // The answer waits for the model to end the response it is in.
    let id = asks["question"]["id"].clone();
    let answer = json!({"id": id, "text": "Rivers"});
    let waiting = std::thread::scope(|scope| {
        let next = scope.spawn(|| news(&host, answer));
        let told = cloud.told(2);
        assert_eq!(
            told[1],
            json!({"type": "function_call_output", "call_id": "call-r1", "output": "Rivers"})
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(cloud.frames_of("response.create").is_empty());
        cloud.done("r1", "completed");
        asked_at_once(&cloud, 1);
        cloud.says("r2", "It's Rivers.", 1);
        cloud.done("r2", "completed");
        hears_it_out(&mut callee, "talk:r2");
        cloud.they_say("size", "And for how many hours?");
        cloud.says("r3", "One moment, let me check.", 1);
        cloud.calls("r3", "ask", r#"{"question": "How long will they stay?"}"#);
        next.join().unwrap()
    });
    // Only what's new since the last question.
    assert_eq!(waiting["question"]["text"], "How long will they stay?");
    assert_eq!(
        waiting["said"],
        json!([
            "You: It's Rivers.",
            "They: And for how many hours?",
            "You: One moment, let me check."
        ])
    );
    nothing_reached_the_host(&sense);
    sense.stop();
}

/// The line carries this many seconds of silence from them, and as much of what we've said is
/// played meanwhile.
fn time_passes(cloud: &FakeCloud, peer: &mut TwilioPeer, seconds: f32) {
    let before = cloud.heard().len();
    let frames = (seconds * 50.0) as usize;
    for _ in 0..frames {
        peer.media(&[0xff; 160]);
    }
    assert!(wait_until(WAIT, || cloud.heard().len() - before == frames * 160));
}

#[test]
fn talking_over_the_model_stops_it_and_tells_it_what_was_heard() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut callee = the_model_holds_the_call(&cloud, &host, &sense);
    let opening = played(&callee.heard);
    time_passes(&cloud, &mut callee, 1.0);
    cloud.says("r1", "We'd like a table by the window at eight.", 4);
    assert!(callee.hear_until(|h| played(h) == opening + 32_000));
    time_passes(&cloud, &mut callee, 1.0);
    cloud.starts_talking("wait");
    assert!(callee.hear_until(|h| !of_event(h, "clear").is_empty()));
    let truncated = || cloud.frames_of("conversation.item.truncate");
    assert!(wait_until(WAIT, || truncated().len() == 1));
    assert_eq!(
        truncated()[0],
        json!({"type": "conversation.item.truncate", "item_id": "item-r1",
            "content_index": 0, "audio_end_ms": 1_000})
    );
    // What the model still sends of it isn't played.
    cloud.push(
        json!({"type": "response.output_audio.delta", "response_id": "r1",
        "item_id": "item-r1", "content_index": 0, "delta": reply_audio(1)}),
    );
    cloud.done("r1", "cancelled");
    cloud.stops_talking("wait");
    cloud.writes_down("wait", "Sorry, which day?");
    cloud.says("r2", "Tonight.", 1);
    cloud.calls("r2", "ask", r#"{"question": "Is tonight right?"}"#);
    cloud.done("r2", "completed");
    hears_it_out(&mut callee, "talk:r2");
    assert_eq!(played(&callee.heard), opening + 32_000 + 8_000);
    let said = news(&host, Value::Null)["said"].clone();
    assert_eq!(
        said.as_array().unwrap()[2..],
        [
            "You: We'd like a table by the window at eight. (cut off)",
            "They: Sorry, which day?",
            "You: Tonight."
        ]
    );
    assert!(host.recv_method(method::BARGE_IN, Duration::ZERO).is_none());
    nothing_reached_the_host(&sense);
    sense.stop();
}

fn hung_up(cloud: &FakeCloud) -> bool {
    hung_up_on(cloud, FOLLOWED)
}

fn hung_up_on(cloud: &FakeCloud, call_id: &str) -> bool {
    let calls = cloud.rest_calls();
    calls
        .iter()
        .any(|(_, path, form)| path.contains(call_id) && form["Status"] == "completed")
}

#[test]
fn the_model_hangs_up_once_its_goodbye_is_heard_and_not_while_they_talk() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut callee = the_model_holds_the_call(&cloud, &host, &sense);
    cloud.says("r1", "Thanks, bye!", 1);
    cloud.calls("r1", "hang_up", "{}");
    cloud.done("r1", "completed");
    assert!(callee.hear_until(|h| heard_mark(h, "talk:r1")));
    std::thread::sleep(Duration::from_millis(200));
    assert!(!hung_up(&cloud), "they hadn't heard the goodbye");
    // They have something to add.
    cloud.starts_talking("oh");
    let told = cloud.told(2);
    assert_eq!(told[1]["call_id"], "call-r1");
    let why = told[1]["output"].as_str().unwrap();
    assert!(why.contains("still open"), "{why}");
    cloud.stops_talking("oh");
    cloud.writes_down("oh", "Oh, do you have a car?");
    cloud.says("r2", "No. Bye now!", 1);
    cloud.calls("r2", "hang_up", "{}");
    cloud.done("r2", "completed");
    assert!(callee.hear_until(|h| heard_mark(h, "talk:r2")));
    assert!(!hung_up(&cloud));
    hears_it_out(&mut callee, "talk:r2");
    assert!(wait_until(WAIT, || hung_up(&cloud)));

    let over = news(&host, Value::Null);
    assert_eq!(
        (&over["news"], &over["ended_by"]),
        (&json!("over"), &json!("you"))
    );
    assert!(over["seconds"].is_u64(), "{over}");
    let said = over["said"].as_array().unwrap();
    assert_eq!(said.last().unwrap(), "You: No. Bye now!");
    // Taken once, they are still there for an agent whose first answer got lost.
    assert_eq!(news(&host, Value::Null), over);
    nothing_reached_the_host(&sense);
    sense.stop();
}

#[test]
fn a_stopping_sense_ends_a_call_the_model_holds_with_a_word_and_the_agent_hears_why() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let listen = sense.local_addr().unwrap();
    let mut callee = the_model_holds_the_call(&cloud, &host, &sense);
    cloud.starts_talking("late");
    std::thread::sleep(Duration::from_millis(200));
    let stopping = std::thread::spawn(move || sense.stop());
    assert!(!callee.closed_within(Duration::from_millis(300)));
    cloud.stops_talking("late");
    cloud.writes_down("late", "Eight is fine.");
    assert!(callee.closed());
    let over = news(&host, Value::Null);
    assert_eq!(
        (&over["news"], &over["ended_by"]),
        (&json!("over"), &json!("a stopping voice sense"))
    );
    let said = over["said"].as_array().unwrap();
    assert_eq!(said.last().unwrap(), "They: Eight is fine.");
    hears_sorry_at(listen, &format!("http://{listen}"), FOLLOWED);
    stopping.join().unwrap();
}

#[test]
fn the_words_outlive_a_call_they_end_or_that_loses_the_model() {
    let words = json!([
        "They: Harbour Cafe.",
        format!("You: {OPENING}"),
        "They: Sorry, we're full."
    ]);
    for lost in [false, true] {
        let (cloud, host, sense, _audio) = a_line_that_talks();
        let mut callee = the_model_holds_the_call(&cloud, &host, &sense);
        cloud.they_say("full", "Sorry, we're full.");
        // Written down before the line goes.
        cloud.says("r1", "", 0);
        cloud.done("r1", "completed");
        if lost {
            cloud.says("r2", "", 0);
            std::thread::sleep(Duration::from_millis(100));
            cloud.refuse_sessions.store(true, Ordering::SeqCst);
            cloud.drop_now.store(true, Ordering::SeqCst);
            assert!(wait_until(WAIT, || hung_up(&cloud)));
        } else {
            std::thread::sleep(Duration::from_millis(100));
        }
        callee.send(&json!({"event": "stop", "streamSid": "MZ1"}));
        let over = news(&host, Value::Null);
        assert_eq!(over["news"], "over");
        let by = if lost { "a lost connection" } else { "them" };
        assert_eq!(over["ended_by"], by);
        assert_eq!(over["said"], words);
        assert!(callee.closed());
        nothing_reached_the_host(&sense);
        sense.stop();
    }
}

#[test]
fn a_new_model_session_knows_the_call_so_far_and_the_open_question() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut callee = the_model_holds_the_call(&cloud, &host, &sense);
    cloud.they_say("name", "What name is it?");
    cloud.says("r1", "One moment, let me check.", 1);
    cloud.calls("r1", "ask", r#"{"question": "What name is it for?"}"#);
    cloud.done("r1", "completed");
    hears_it_out(&mut callee, "talk:r1");
    let asks = news(&host, Value::Null);
    let before = cloud.told(1).len();
    cloud.drop_now.store(true, Ordering::SeqCst);
    assert!(wait_until(WAIT, || cloud.sessions.load(Ordering::SeqCst) == 2));
    let told = cloud.told(before + 5);
    let mut sessions = cloud.frames_of("session.update");
    // Whether it answers by itself is said again, in case that changed while the socket was down.
    let listens = sessions.pop().unwrap();
    assert_eq!(
        listens["session"]["audio"]["input"]["turn_detection"]["create_response"],
        true
    );
    let session = sessions.pop().unwrap();
    assert!(
        session["session"]["instructions"]
            .as_str()
            .unwrap()
            .contains("at eight or nine")
    );
    assert_eq!(
        session["session"]["audio"]["input"]["turn_detection"]["create_response"],
        true
    );
    let told: Vec<_> = told[before..]
        .iter()
        .map(|item| {
            (
                item["role"].as_str().unwrap(),
                item["content"][0]["text"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        told[..4],
        [
            ("user", "Harbour Cafe."),
            ("assistant", OPENING),
            ("user", "What name is it?"),
            ("assistant", "One moment, let me check.")
        ]
    );
    assert_eq!(told[4].0, "system");
    assert!(told[4].1.contains("What name is it for?"), "{}", told[4].1);

    // The answer reaches a session that never made the call it answers.
    let id = asks["question"]["id"].clone();
    std::thread::scope(|scope| {
        let next = scope.spawn(|| news(&host, json!({"id": id, "text": "Rivers"})));
        let told = cloud.told(before + 6);
        let answer = told[before + 5]["content"][0]["text"].as_str().unwrap();
        assert!(answer.contains("Rivers"), "{answer}");
        asked_at_once(&cloud, 1);
        // An answer given is still known after another drop.
        let before = cloud.told(1).len();
        cloud.drop_now.store(true, Ordering::SeqCst);
        assert!(wait_until(WAIT, || cloud.sessions.load(Ordering::SeqCst) == 3));
        let told = cloud.told(before + 5);
        let known = told[before + 4]["content"][0]["text"].as_str().unwrap();
        assert!(
            known.contains("What name is it for?") && known.contains("Rivers"),
            "{known}"
        );
        callee.send(&json!({"event": "stop", "streamSid": "MZ1"}));
        assert_eq!(next.join().unwrap()["news"], "over");
    });
    sense.stop();
}

/// The model had called `hang_up` as they cut in, and its call comes after their first sound.
#[test]
fn a_hang_up_that_comes_as_they_start_to_talk_is_not_done() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut callee = the_model_holds_the_call(&cloud, &host, &sense);
    cloud.says("r1", "Thanks, bye!", 1);
    assert!(callee.hear_until(|h| played(h) > 0));
    cloud.starts_talking("oh");
    cloud.calls("r1", "hang_up", "{}");
    cloud.done("r1", "cancelled");
    let told = cloud.told(2);
    assert_eq!(told[1]["call_id"], "call-r1");
    assert!(told[1]["output"].as_str().unwrap().contains("still open"));
    cloud.stops_talking("oh");
    cloud.writes_down("oh", "Oh, and your number?");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!hung_up(&cloud), "they were asking something");
    sense.stop();
}

/// People say the last thing and hang up, so it is written down after the line is gone.
#[test]
fn the_last_words_before_they_hang_up_are_kept() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut callee = the_model_holds_the_call(&cloud, &host, &sense);
    cloud.says("r1", "Which day suits you?", 1);
    cloud.done("r1", "completed");
    hears_it_out(&mut callee, "talk:r1");
    cloud.starts_talking("bye");
    // The sense has heard that they began.
    cloud.says("r2", "", 0);
    std::thread::sleep(Duration::from_millis(100));
    callee.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    // There is no pause after it for the model to notice, so it is told.
    let commits = || cloud.frames_of("input_audio_buffer.commit").len();
    assert!(wait_until(WAIT, || commits() == 1));
    cloud.writes_down("bye", "Friday at eight. Bye!");
    let over = news(&host, Value::Null);
    assert_eq!(
        (&over["news"], &over["ended_by"]),
        (&json!("over"), &json!("them"))
    );
    let said = over["said"].as_array().unwrap();
    assert_eq!(said.last().unwrap(), "They: Friday at eight. Bye!");
    assert!(callee.closed());
    sense.stop();
}

/// Times as they are on a call, through the loop that carries it.
#[test]
fn a_question_that_waits_is_spoken_about_on_the_line() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut callee = the_model_holds_the_call(&cloud, &host, &sense);
    let asked = Instant::now();
    cloud.says("r1", "One moment, let me check.", 1);
    cloud.calls("r1", "ask", r#"{"question": "Which day?"}"#);
    cloud.done("r1", "completed");
    hears_it_out(&mut callee, "talk:r1");
    let notes = || {
        let items = cloud.frames_of("conversation.item.create");
        let system = items
            .iter()
            .filter(|i| i["item"]["role"] == "system")
            .count();
        let outputs = cloud.told(1);
        let outputs = outputs
            .iter()
            .filter(|i| i["type"] == "function_call_output");
        (
            system,
            outputs.count(),
            cloud.frames_of("response.create").len(),
        )
    };
    assert!(wait_until(WAIT, || notes() == (1, 0, 1)), "{:?}", notes());
    assert!(asked.elapsed() >= Duration::from_secs(4));
    cloud.says("r2", "Still checking.", 1);
    cloud.done("r2", "completed");
    hears_it_out(&mut callee, "talk:r2");
    assert!(wait_until(WAIT, || notes() == (2, 0, 2)), "{:?}", notes());
    assert!(asked.elapsed() >= Duration::from_secs(16));
    cloud.says("r3", "Still on it.", 1);
    cloud.done("r3", "completed");
    hears_it_out(&mut callee, "talk:r3");
    assert!(wait_until(WAIT, || notes() == (2, 1, 3)), "{:?}", notes());
    assert!(asked.elapsed() >= Duration::from_secs(30));
    let told = cloud.told(4);
    for note in &told[1..3] {
        let text = note["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("still checking"), "{text}");
    }
    assert!(
        told[3]["output"]
            .as_str()
            .unwrap()
            .contains("No answer came")
    );
    sense.stop();
}

/// Without a speech model the Realtime model reads the opening, and says what it read.
#[test]
fn an_opening_the_model_reads_is_written_down_once() {
    for old in [false, true] {
        let (cloud, host, sense, _audio) = phone_line_with(|bridge| {
            bridge.talks = true;
            bridge.speech_model = None;
        });
        cloud.hold_next_reply.store(true, Ordering::SeqCst);
        let asked = json!({"to": "+15550142", "opening": OPENING, "follow": true});
        let (mut callee, _) = they_pick_up_when_asked(&host, &sense, asked);
        assert!(hears_us(&mut callee, WAIT).is_some());
        let kind = |of: &str| match old {
            true => format!("response.audio_transcript.{of}"),
            false => format!("response.output_audio_transcript.{of}"),
        };
        let transcript = |id: &str, text: &str| {
            let item = format!("item-{id}");
            cloud.push(
                json!({"type": kind("delta"), "response_id": id, "item_id": item, "delta": text}),
            );
            cloud.push(
                json!({"type": kind("done"), "response_id": id, "item_id": item,
                "output_index": 0, "content_index": 0, "transcript": text}),
            );
        };
        transcript("rt-1", OPENING);
        cloud.done("rt-1", "completed");
        hears_it_out(&mut callee, "open:CA-OUT1");
        assert!(wait_until(WAIT, || cloud.frames_of("session.update").len() == 2));
        cloud.says("r1", "", 0);
        transcript("r1", "Are you there?");
        cloud.calls("r1", "ask", r#"{"question": "Shall I wait?"}"#);
        let said = news(&host, Value::Null)["said"].clone();
        assert_eq!(
            said,
            json!([format!("You: {OPENING}"), "You: Are you there?"])
        );
        sense.stop();
    }
}

/// Whoever asked for a call and never heard its id finds it by what it was asked for under.
#[test]
fn a_call_is_found_by_the_key_it_was_asked_for_under() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let asked = json!({"to": "+15550142", "opening": OPENING, "follow": true, "key": "k1"});
    let (_callee, _) = they_pick_up_when_asked(&host, &sense, asked);
    let found = follow(&host, json!({"key": "k1"}));
    assert_eq!(found, json!({"news": "none", "call_id": "CA-OUT1"}));
    let other = act(
        &host,
        "other",
        ActionName::VoiceFollow,
        json!({"key": "k2"}),
    );
    assert_eq!(other["status"], "error", "{other}");
    assert_eq!(placed_calls(&cloud).len(), 1);
    // A word from the agent that answers no question.
    let note = json!({"text": "Wrong number: apologise.", "note": true, "once": "a"});
    for _ in 0..2 {
        follow(&host, json!({"call_id": "CA-OUT1", "answer": note}));
    }
    let told = || cloud.frames_of("conversation.item.create");
    let notes = || {
        let told = told();
        let text = |f: &Value| f["item"]["content"][0]["text"].to_string();
        told.iter()
            .filter(|f| text(f).contains("apologise"))
            .count()
    };
    assert!(wait_until(WAIT, || notes() > 0));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(notes(), 1);
    sense.stop();
}

/// A model that can't hold a conversation says so before a call, not on it.
#[test]
fn a_voice_that_talks_is_checked_with_the_session_it_will_need() {
    let (cloud, addr) = FakeCloud::start();
    let mut cfg = bridge_config(addr);
    assert_eq!(verify_credentials(&cfg), Ok(()));
    assert!(cloud.frames_of("session.update").is_empty());
    cfg.talks = true;
    assert_eq!(verify_credentials(&cfg), Ok(()));
    let session = cloud.frames_of("session.update").remove(0)["session"].clone();
    assert_eq!(session["tools"].as_array().unwrap().len(), 4);
    cfg.transcription_model = "gpt-nope".into();
    let Err(CredentialProblem::Rejected(why)) = verify_credentials(&cfg) else {
        panic!("it can hold no call");
    };
    assert!(why.starts_with("OpenAI turned down"), "{why}");
}

#[test]
fn voice_live_is_reached_and_set_up_as_it_was_when_it_worked() {
    let mut cfg = BridgeConfig::new(ACCOUNT_SID, TWILIO_TOKEN, OPENAI_KEY);
    cfg.realtime_model = "gpt-realtime-2.1".into();
    cfg.on_azure("https://openai-phone.services.ai.azure.com/");
    assert_eq!(
        cfg.realtime_url(),
        "wss://openai-phone.services.ai.azure.com/voice-live/realtime?api-version=v1&model=gpt-realtime-2.1"
    );
    cfg.on_azure("https://phone.openai.azure.com");
    assert!(!cfg.voice_live);

    let voice_live = |bridge: &mut BridgeConfig| {
        bridge.voice_live = true;
        bridge.talks = true;
        bridge.realtime_model = "gpt-realtime-2.1".into();
        bridge.transcription_model = "mai-transcribe-2".into();
    };
    // Its start-up check asks nothing of a deployment it hasn't got.
    let (_cloud, addr) = FakeCloud::start();
    let mut good = bridge_config(addr);
    good.on_azure(&format!("http://{addr}"));
    voice_live(&mut good);
    good.speech_model = Some("tts".into());
    assert_eq!(verify_credentials(&good), Ok(()));
    good.transcription_model = "gpt-nope".into();
    let Err(CredentialProblem::Rejected(why)) = verify_credentials(&good) else {
        panic!("a session it turns down can take no calls");
    };
    assert!(why.contains("no such model"), "{why}");

    let (cloud, host, sense, _audio) = phone_line_with(voice_live);
    let _callee = the_model_holds_the_call(&cloud, &host, &sense);
    let mut first = cloud.frames_of("session.update").remove(0);
    let session = first["session"].as_object_mut().unwrap();
    assert!(session.remove("instructions").is_some());
    assert_eq!(
        session.remove("tools").unwrap().as_array().unwrap().len(),
        4
    );
    assert_eq!(
        first,
        json!({"type": "session.update", "session": {
            "type": "realtime",
            "output_modalities": ["audio"],
            "reasoning": {"effort": "low"},
            "tool_choice": "auto",
            "audio": {
                "input": {
                    "format": {"type": "audio/pcmu"},
                    "transcription": {"model": "mai-transcribe-2"},
                    "turn_detection": {"type": "server_vad", "create_response": false,
                        "interrupt_response": false, "silence_duration_ms": 500},
                },
                "output": {"format": {"type": "audio/pcmu"}, "voice": "cedar"},
            },
        }})
    );
    sense.stop();
}

#[test]
fn a_call_nobody_follows_or_a_voice_that_may_not_talk_is_the_agents_turn_by_turn() {
    for (talks, follow) in [(true, false), (false, true)] {
        let (cloud, host, sense, _audio) = phone_line_with(|bridge| bridge.talks = talks);
        let hello = host.handshakes.lock().unwrap().recv_timeout(WAIT).unwrap();
        let can = hello.capabilities.actions.contains(&"voice_follow".into());
        assert_eq!(can, talks);
        let mut asked = json!({"to": "+15550142", "purpose": "to book dinner", "opening": OPENING,
            "shared": true});
        if follow {
            asked["follow"] = json!(true);
        }
        let (mut callee, placed) = they_pick_up_when_asked(&host, &sense, asked);
        assert_eq!(placed.get("talks"), None);
        hears_it_out(&mut callee, "open:CA-OUT1");
        cloud.they_say("yes", "Yes, at eight.");
        let (_, heard) = texts(&host);
        assert!(heard[0].contains("A voicemail says only"), "{heard:?}");
        assert_eq!(heard[1], "Yes, at eight.");
        // The agent hears of words nobody could write down, and speaks for itself.
        cloud.starts_talking("mumble");
        cloud.stops_talking("mumble");
        let kind = "conversation.item.input_audio_transcription.failed";
        cloud.push(json!({"type": kind, "item_id": "mumble"}));
        let (_, heard) = texts(&host);
        assert!(heard[0].contains("couldn't be written down"), "{heard:?}");
        let session = cloud.frames_of("session.update");
        assert_eq!(session.len(), 1);
        assert_eq!(session[0]["session"].get("tools"), None);
        assert!(cloud.frames_of("conversation.item.create").is_empty());
        sense.stop();
    }
}

/// A network that goes away closes nothing, so a silent line is asked whether it is still there.
#[test]
fn a_line_that_is_gone_ends_the_call_and_a_silent_one_does_not() {
    let wait = Duration::from_millis(400);
    let (_cloud, host, sense, _audio) =
        phone_line_that_waits(Some(wait), |bridge| bridge.talks = true);
    let asked = json!({"to": "+15550142", "purpose": "to book dinner", "opening": OPENING,
        "follow": true});
    let (mut callee, placed) = they_pick_up_when_asked(&host, &sense, asked);
    assert_eq!(placed["talks"], true);
    // Reading is what answers the pings. It sends nothing else.
    assert!(!callee.hear_within(5 * wait, |_| false));
    assert_eq!(
        sense.handler().active_calls(),
        1,
        "a silent line is still a call"
    );

    // Its socket stays open, and nobody is behind it any more.
    assert!(wait_until(WAIT, || sense.handler().active_calls() == 0));
    let over = follow(&host, json!({"call_id": FOLLOWED}));
    assert_eq!(
        (&over["news"], &over["ended_by"]),
        (&json!("over"), &json!("a lost connection"))
    );
    drop(callee);
    sense.stop();
}

/// What they say while the socket is down is heard by a session that already knows the call: it
/// answers by itself as soon as they stop.
#[test]
fn a_new_session_knows_the_call_before_it_hears_a_word() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut callee = the_model_holds_the_call(&cloud, &host, &sense);
    let (entered, opening) = mpsc::channel();
    let (release, go_on) = mpsc::channel();
    *cloud.handshake.lock().unwrap() = Some(HeldHandshake {
        entered,
        release: go_on,
    });
    let from = cloud.model_frames.lock().unwrap().len();
    cloud.drop_now.store(true, Ordering::SeqCst);
    opening.recv_timeout(WAIT).unwrap();
    for _ in 0..5 {
        callee.media(&[0x10; 160]);
    }
    std::thread::sleep(Duration::from_millis(200));
    release.send(()).unwrap();
    let after = || cloud.model_frames.lock().unwrap()[from..].to_vec();
    let is = |frame: &Value, kind: &str| frame["type"] == kind;
    let heard = |frames: &[Value]| (frames.iter()).position(|f| is(f, "input_audio_buffer.append"));
    assert!(wait_until(WAIT, || heard(&after()).is_some()));
    std::thread::sleep(Duration::from_millis(200));
    let frames = after();
    let last_told = frames
        .iter()
        .rposition(|f| is(f, "conversation.item.create"));
    // A few of the old session's frames can come first, so it counts from the new one's.
    let new = frames.iter().position(|f| is(f, "session.update")).unwrap();
    let first_heard = heard(&frames[new..]).unwrap() + new;
    assert!(last_told.unwrap() < first_heard, "{frames:?}");
    sense.stop();
}

/// The agent's side can lose its connection while the phone is still being dialed, and ask again
/// under the key it asked for the call by.
#[test]
fn a_call_asked_for_by_key_says_what_became_of_it_when_nobody_answers() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let asked = json!({"to": "+15550142", "purpose": "to book dinner", "opening": OPENING,
        "follow": true, "key": "k1"});
    place_call(&host, "place", asked);
    assert!(wait_until(WAIT, || !placed_calls(&cloud).is_empty()));
    let ringing = || sense.handler().dialer().is_ringing(FOLLOWED);
    assert!(wait_until(WAIT, ringing));
    let still = follow(&host, json!({"key": "k1"}));
    assert_eq!(
        (&still["news"], &still["call_id"]),
        (&json!("none"), &json!(FOLLOWED))
    );
    let missed = [("CallSid", FOLLOWED), ("CallStatus", "no-answer")];
    let listen = sense.local_addr().unwrap();
    webhook_at(listen, &format!("http://{listen}"), "/call-status", &missed);
    let placed = &frames(&host, &[method::ACTION_RESULT])[method::ACTION_RESULT];
    assert_eq!(placed["result"]["outcome"], "no-answer");
    for by in [json!({"key": "k1"}), json!({"call_id": FOLLOWED})] {
        let news = follow(&host, by);
        assert_eq!(
            (
                &news["news"],
                &news["outcome"],
                &news["call_id"],
                &news["key"]
            ),
            (
                &json!("unanswered"),
                &json!("no-answer"),
                &json!(FOLLOWED),
                &json!("k1")
            )
        );
    }
    assert_eq!(placed_calls(&cloud).len(), 1);
    sense.stop();
}

const RANG: &str = "CA-IN";
const GREETING: &str = "Hi, this is Night Desk.";

/// Somebody rings an agent whose voice may talk, and has heard the greeting. The host has had the
/// message that says so.
fn they_ring(cloud: &FakeCloud, host: &MockHost, sense: &VoiceSense) -> TwilioPeer {
    cloud.has_read(1);
    let mut caller = dial_in_local(sense.local_addr().unwrap(), RANG);
    let (inbound, _) = texts(host);
    assert_eq!(inbound["idempotency_key"], "voice:connected:CA-IN");
    hears_it_out(&mut caller, "open:CA-IN");
    assert!(wait_until(WAIT, || answers_by_itself(cloud)));
    caller
}

/// The key the host gives the `n`th thing a turn writes, by the message that turn has: `about`.
fn turn_key(about: &str, n: u32) -> String {
    format!("out:voice:voice_pstn:voice:{about}:{n}")
}

/// Whether the model has been told to answer what it hears.
fn answers_by_itself(cloud: &FakeCloud) -> bool {
    let sessions = cloud.frames_of("session.update");
    sessions.last().is_some_and(|last| {
        last["session"]["audio"]["input"]["turn_detection"]["create_response"] == true
    })
}

/// The model is asked to speak for the `n`th time, and not because of a silence: a few seconds of
/// one would ask it too, well within `WAIT`.
fn asked_at_once(cloud: &FakeCloud, n: usize) {
    let asked = || cloud.frames_of("response.create").len();
    assert!(wait_until(WAIT, || asked() >= n));
    let mut asks = 0;
    for frame in cloud.model_frames.lock().unwrap().iter() {
        if frame["type"] == "response.create" {
            asks += 1;
            if asks == n {
                return;
            }
        }
        let note = frame["item"].to_string();
        let silence = ["said nothing for", "no answer yet", "Nothing more has come"];
        assert!(!silence.iter().any(|s| note.contains(s)), "{note}");
    }
}

/// The agent's turn writes `text`, as its message `key`.
fn the_agent_writes(host: &MockHost, id: u64, key: &str, text: &str) -> Value {
    let reply = outbound(host, RANG, key, text);
    assert!(host.push(method::OUTBOUND, &reply, Some(id)));
    recv_response(host, id, WAIT).unwrap()
}

/// The agent hangs up on a caller with these last words. `during` gets the mark that follows them.
fn the_agent_hangs_up(
    host: &MockHost,
    caller: &mut TwilioPeer,
    last_words: &str,
    during: impl FnOnce(&mut TwilioPeer, &str),
) -> Value {
    let from = caller.heard.len();
    std::thread::scope(|scope| {
        let args = json!({"call_id": RANG, "last_words": last_words});
        let id = format!("end-{from}");
        let end = scope.spawn(move || act(host, &id, ActionName::VoiceEndCall, args));
        let last = |h: &[Value]| {
            let marks = of_event(&h[from..], "mark").into_iter();
            let mut names = marks.filter_map(|m| m["mark"]["name"].as_str());
            names.find(|n| n.starts_with("last:")).map(str::to_string)
        };
        assert!(caller.hear_until(|h| last(h).is_some()), "no last words");
        let mark = last(&caller.heard).unwrap();
        during(caller, &mark);
        end.join().unwrap()
    })
}

#[test]
fn a_caller_is_answered_by_the_model_once_greeted() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    cloud.has_read(1);
    let mut caller = dial_in_local(sense.local_addr().unwrap(), RANG);
    // The agent hears of the call while the greeting plays.
    let (inbound, said) = texts(&host);
    assert_eq!(inbound["idempotency_key"], "voice:connected:CA-IN");
    assert_eq!(said.len(), 1);
    assert!(said[0].contains(GREETING), "{said:?}");
    assert!(said[0].contains("who this is"), "{said:?}");
    assert!(!answers_by_itself(&cloud), "they are still being greeted");
    hears_it_out(&mut caller, "open:CA-IN");
    assert!(wait_until(WAIT, || answers_by_itself(&cloud)));

    let first = cloud.frames_of("session.update")[0]["session"].clone();
    let brief = first["instructions"].as_str().unwrap();
    for part in ["You are Night Desk", GREETING, "rang you", "ask"] {
        assert!(brief.contains(part), "no {part:?} in {brief}");
    }
    assert!(!brief.contains("+15550101"), "{brief}");
    let tools = first["tools"].as_array().unwrap().iter();
    let tools: Vec<_> = tools.map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(tools, ["ask", "hang_up", "stay_quiet"]);

    let before = played(&caller.heard);
    cloud.they_say("hi", "Hi, how are you?");
    cloud.says("r1", "Good, thanks. And you?", 1);
    cloud.done("r1", "completed");
    hears_it_out(&mut caller, "talk:r1");
    assert_eq!(played(&caller.heard) - before, 8_000);
    assert!(cloud.frames_of("response.create").is_empty());
    no_inbound(&host, Duration::from_millis(300));
    sense.stop();
}

/// The host says whether they may talk to the agent, and can be slow to.
#[test]
fn a_caller_who_speaks_before_the_host_lets_them_in_is_answered_once_it_does() {
    let (cloud, host, sense, _audio) = phone_line_to(false, None, |bridge| bridge.talks = true);
    cloud.has_read(1);
    let mut caller = dial_in_local(sense.local_addr().unwrap(), RANG);
    let connected = host.recv_method(method::INBOUND, WAIT);
    let Some(Frame::Request { id, .. }) = connected else {
        panic!("the host never heard that they rang");
    };
    hears_it_out(&mut caller, "open:CA-IN");
    cloud.they_say("hi", "Hi, is that you?");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!answers_by_itself(&cloud));
    assert!(cloud.frames_of("response.create").is_empty());
    host.answer(id, &json!({"accepted": true, "duplicate": false}));
    asked_at_once(&cloud, 1);
    assert!(answers_by_itself(&cloud));
    sense.stop();
}

#[test]
fn a_stranger_hears_the_hosts_last_words_and_never_the_model() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    host.accepts.store(false, Ordering::SeqCst);
    cloud.has_read(1);
    let mut caller = dial_in_local(sense.local_addr().unwrap(), RANG);
    let (inbound, _) = texts(&host);
    assert_eq!(inbound["idempotency_key"], "voice:connected:CA-IN");
    hears_it_out(&mut caller, "open:CA-IN");
    let sorry = "Sorry, I can't take this call.";
    // They talk over it, so the line stays open. The host hears what they say, and tries again.
    let kept = the_agent_hangs_up(&host, &mut caller, sorry, |_, _| {
        cloud.starts_talking("wait");
        cloud.stops_talking("wait");
    });
    assert_eq!(kept["status"], "error", "{kept}");
    // Only now: waiting for that result passes over any other message.
    cloud.writes_down("wait", "Wait, it's only me.");
    assert!(!hung_up_on(&cloud, RANG));
    let (_, said) = texts(&host);
    assert_eq!(said.last().unwrap(), "Wait, it's only me.");
    let ended = the_agent_hangs_up(&host, &mut caller, sorry, |caller, mark| {
        std::thread::sleep(Duration::from_millis(200));
        assert!(!hung_up_on(&cloud, RANG), "they hadn't heard it");
        hears_it_out(caller, mark);
    });
    assert_eq!(ended["status"], "ok", "{ended}");
    assert!(hung_up_on(&cloud, RANG));
    caller.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    assert!(caller.closed());
    assert!(!answers_by_itself(&cloud));
    assert!(cloud.frames_of("response.create").is_empty());
    sense.stop();
}

#[test]
fn what_the_model_asks_is_a_message_and_the_reply_its_answer() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut caller = they_ring(&cloud, &host, &sense);
    cloud.they_say("when", "When is dinner?");
    cloud.says("r1", "One moment, let me check.", 1);
    cloud.calls("r1", "ask", r#"{"question": "When is dinner tonight?"}"#);
    let (inbound, said) = texts(&host);
    assert_eq!(inbound["idempotency_key"], "voice:ask:CA-IN:q1");
    assert_eq!(inbound["conversation_id"], RANG);
    assert_eq!(inbound["sender_external_id"], "+15550101");
    // It waits for a turn of its own, or the reply couldn't name it.
    assert_eq!(inbound["transport_meta"]["mode"], "queue");
    assert!(said[0].contains("\"When is dinner tonight?\""), "{said:?}");
    // An answer sent that way wouldn't name the question, and what the turn writes would be lost.
    assert!(said[0].contains("not with send_message"), "{said:?}");
    let words = format!("You: {GREETING}\nThey: When is dinner?\nYou: One moment, let me check.");
    assert_eq!(said[1..], [words]);

    // Delivered twice, it answers once.
    let first = the_agent_writes(&host, 1, &turn_key("ask:CA-IN:q1", 1), "At eight.");
    assert_eq!(
        the_agent_writes(&host, 2, &turn_key("ask:CA-IN:q1", 1), "At eight."),
        first
    );
    cloud.done("r1", "completed");
    let asked = || cloud.frames_of("response.create").len();
    assert!(wait_until(WAIT, || asked() == 1));
    let told = cloud.told(2);
    let answer =
        json!({"type": "function_call_output", "call_id": "call-r1", "output": "At eight."});
    assert_eq!(told[1..], [answer]);
    cloud.says("r2", "It's at eight.", 1);
    cloud.done("r2", "completed");
    hears_it_out(&mut caller, "talk:r1");
    hears_it_out(&mut caller, "talk:r2");

    // The rest of what the turn writes is for the model too, which has more to say then.
    the_agent_writes(&host, 3, &turn_key("ask:CA-IN:q1", 2), "And it's pasta.");
    let told = cloud.told(3);
    assert_eq!(told[2]["role"], "system");
    assert!(told[2].to_string().contains("And it's pasta."), "{told:?}");
    asked_at_once(&cloud, 2);
    cloud.says("r3", "It's pasta.", 1);
    cloud.done("r3", "completed");
    hears_it_out(&mut caller, "talk:r3");

    // The next question brings only what's new.
    cloud.they_say("who", "Who's coming?");
    cloud.calls("r4", "ask", r#"{"question": "Who is coming to dinner?"}"#);
    let (inbound, said) = texts(&host);
    assert_eq!(inbound["idempotency_key"], "voice:ask:CA-IN:q2");
    assert_eq!(
        said[1],
        "You: It's at eight.\nYou: It's pasta.\nThey: Who's coming?"
    );
    // Only the greeting was read out as it was written.
    assert_eq!(cloud.speech.lock().unwrap().len(), 1);
    sense.stop();
}

#[test]
fn a_reply_to_no_question_is_for_the_model_to_know() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut caller = they_ring(&cloud, &host, &sense);
    let before = played(&caller.heard);
    let key = turn_key("connected:CA-IN", 1);
    let receipt = the_agent_writes(&host, 1, &key, "This is Sam, about dinner.");
    assert_eq!(receipt["external_message_id"], format!("resp:{key}"));
    let told = cloud.told(2);
    assert_eq!(told[1]["role"], "system");
    assert!(told[1].to_string().contains("This is Sam, about dinner."));
    // It cuts in on nobody, and nobody hears it.
    assert_eq!(hears_us_after(&mut caller, before), 0);
    assert!(cloud.frames_of("response.create").is_empty());
    assert_eq!(cloud.speech.lock().unwrap().len(), 1);
    sense.stop();
}

/// How much more of us they hear in a moment.
fn hears_us_after(peer: &mut TwilioPeer, before: usize) -> usize {
    peer.hear_within(Duration::from_millis(500), |h| played(h) > before);
    played(&peer.heard) - before
}

#[test]
fn a_call_that_is_over_is_one_message_with_all_that_was_said() {
    for ours in [false, true] {
        let (cloud, host, sense, _audio) = a_line_that_talks();
        let mut caller = they_ring(&cloud, &host, &sense);
        cloud.they_say("late", "Tell Sam I'm late.");
        cloud.says("r1", "I will. Bye!", 1);
        if ours {
            cloud.calls("r1", "hang_up", "{}");
        }
        cloud.done("r1", "completed");
        hears_it_out(&mut caller, "talk:r1");
        assert!(wait_until(WAIT, || hung_up_on(&cloud, RANG) == ours));
        caller.send(&json!({"event": "stop", "streamSid": "MZ1"}));
        let (inbound, said) = texts(&host);
        assert_eq!(inbound["idempotency_key"], "voice:over:CA-IN");
        assert_eq!(inbound["sender_external_id"], "+15550101");
        let who = if ours { "you hung up" } else { "they hung up" };
        assert!(
            said[0].contains(who) && said[0].contains("second"),
            "{said:?}"
        );
        let words = format!("You: {GREETING}\nThey: Tell Sam I'm late.\nYou: I will. Bye!");
        assert_eq!(said[1..], [words]);
        assert!(caller.closed());
        no_inbound(&host, Duration::from_millis(300));
        // A turn that was still writing hears that nobody is there.
        let late = outbound(&host, RANG, "turn:9", "Hello?");
        assert!(host.push(method::OUTBOUND, &late, Some(9)));
        assert!(recv_response(&host, 9, WAIT).unwrap_err().is_call_ended());
        sense.stop();
    }
}

#[test]
fn the_agents_last_words_are_heard_and_are_in_what_was_said() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut caller = they_ring(&cloud, &host, &sense);
    // They talk over the first goodbye, and the model goes on from there.
    let kept = the_agent_hangs_up(&host, &mut caller, "Bye now!", |_, _| {
        cloud.they_say("wait", "Wait!");
    });
    assert_eq!(kept["status"], "error", "{kept}");
    let told = cloud.told(3);
    assert_eq!(told[1]["role"], "assistant");
    assert_eq!(told[1]["content"][0]["text"], "Bye now!");
    assert!(told[2].to_string().contains("didn't hear all"), "{told:?}");
    let ended = the_agent_hangs_up(&host, &mut caller, "Goodbye, Sam.", |caller, mark| {
        std::thread::sleep(Duration::from_millis(200));
        assert!(!hung_up_on(&cloud, RANG), "they hadn't heard it");
        hears_it_out(caller, mark);
    });
    assert_eq!(ended["status"], "ok", "{ended}");
    assert!(hung_up_on(&cloud, RANG));
    caller.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    let (_, said) = texts(&host);
    assert!(said[0].contains("you hung up"), "{said:?}");
    let words =
        format!("You: {GREETING}\nYou: Bye now! (cut off)\nThey: Wait!\nYou: Goodbye, Sam.");
    assert_eq!(said[1], words);
    sense.stop();
}

#[test]
fn a_question_asked_while_the_host_is_away_arrives_once_and_is_answered() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut caller = they_ring(&cloud, &host, &sense);
    host.drop_connection();
    cloud.they_say("when", "When is dinner?");
    cloud.says("r1", "One moment, let me check.", 1);
    cloud.calls("r1", "ask", r#"{"question": "When is dinner?"}"#);
    cloud.done("r1", "completed");
    hears_it_out(&mut caller, "talk:r1");
    let (inbound, _) = texts(&host);
    assert_eq!(inbound["idempotency_key"], "voice:ask:CA-IN:q1");
    no_inbound(&host, Duration::from_millis(600));
    the_agent_writes(&host, 1, &turn_key("ask:CA-IN:q1", 1), "At eight.");
    let answers = || {
        let told = cloud.told(1);
        let outputs = told.iter().filter(|i| i["call_id"] == "call-r1");
        outputs.filter(|i| i["output"] == "At eight.").count()
    };
    assert!(wait_until(WAIT, || answers() == 1));
    sense.stop();
}

/// What the model was given as the output of the tool it called in `response`.
fn output_of(cloud: &FakeCloud, response: &str) -> Vec<String> {
    let call = format!("call-{response}");
    let told = cloud.told(1).into_iter();
    let outputs = told.filter(|item| item["call_id"] == call.as_str());
    outputs
        .map(|item| item["output"].as_str().unwrap().to_string())
        .collect()
}

fn cancelled(cloud: &FakeCloud, response: &str) -> bool {
    let frames = cloud.frames_of("response.cancel");
    frames.iter().any(|f| f["response_id"] == response)
}

#[test]
fn a_reply_answers_the_question_its_turn_was_given_and_no_other() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let _caller = they_ring(&cloud, &host, &sense);
    cloud.they_say("when", "When is dinner?");
    cloud.calls("r1", "ask", r#"{"question": "When is dinner?"}"#);
    texts(&host);
    // The turn that began as they rang is still writing.
    the_agent_writes(&host, 1, &turn_key("connected:CA-IN", 1), "This is Sam.");
    // So is a tool of its own, and the host.
    let own = "tool:send_message:voice_pstn:CA-IN:call-1:digest";
    the_agent_writes(&host, 2, own, "Sam likes to be asked.");
    let notice = "notice:voice:voice_pstn:voice:ask:CA-IN:q1:1:1";
    the_agent_writes(&host, 3, notice, "I'm having trouble.");
    for other in ["ask:CA-IN:q12", "ask:CA-OUT:q1", "ask:CA-IN:q1:x"] {
        the_agent_writes(&host, 4, &turn_key(other, 1), "Not this one.");
    }
    cloud.told(7);
    assert!(output_of(&cloud, "r1").is_empty());
    // One the host picks up again after an outage has a key with more in front.
    let again = "out:owed:v2:voice:voice_pstn:voice:ask:CA-IN:q1:1";
    the_agent_writes(&host, 5, again, "At eight.");
    assert!(wait_until(WAIT, || output_of(&cloud, "r1") == ["At eight."]));

    cloud.calls("r2", "ask", r#"{"question": "Who is coming?"}"#);
    texts(&host);
    the_agent_writes(&host, 6, &turn_key("ask:CA-IN:q1", 2), "It's pasta.");
    cloud.told(9);
    assert!(output_of(&cloud, "r2").is_empty(), "it was about dinner");
    the_agent_writes(&host, 7, &turn_key("ask:CA-IN:q2", 1), "Robin.");
    assert!(wait_until(WAIT, || output_of(&cloud, "r2") == ["Robin."]));
    sense.stop();
}

/// Somebody the agent stops knowing while they talk, or never quite did.
#[test]
fn a_caller_the_host_turns_away_later_loses_the_model_for_good() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut caller = they_ring(&cloud, &host, &sense);
    host.accepts.store(false, Ordering::SeqCst);
    cloud.they_say("when", "When is dinner?");
    cloud.says("r1", "One moment, let me check.", 1);
    cloud.calls("r1", "ask", r#"{"question": "When is dinner?"}"#);
    texts(&host);
    assert!(wait_until(WAIT, || cancelled(&cloud, "r1")));
    assert!(wait_until(WAIT, || !answers_by_itself(&cloud)));
    let last = cloud.frames_of("session.update").pop().unwrap();
    assert_eq!(last["session"]["tools"], json!([]), "{last}");
    // One it had begun before it heard so isn't heard either.
    assert!(caller.hear_until(|h| !of_event(h, "clear").is_empty()));
    let before = played(&caller.heard);
    cloud.says("r2", "It's at eight, I think.", 1);
    assert!(wait_until(WAIT, || cancelled(&cloud, "r2")));
    assert_eq!(hears_us_after(&mut caller, before), 0);
    assert!(cloud.frames_of("response.create").is_empty());
    // From here the host has what they say, and the last word.
    cloud.they_say("hello", "Hello?");
    let (inbound, said) = texts(&host);
    assert_eq!(inbound["idempotency_key"], "voice:tx:CA-IN:hello");
    assert_eq!(said, ["Hello?"]);
    let ended = the_agent_hangs_up(&host, &mut caller, "Sorry, I can't talk.", hears_it_out);
    assert_eq!(ended["status"], "ok", "{ended}");
    assert!(hung_up_on(&cloud, RANG));
    sense.stop();
}

#[test]
fn the_model_never_talks_over_the_agents_last_words() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut caller = they_ring(&cloud, &host, &sense);
    // It was about to speak.
    let begins = |id: &str| cloud.push(json!({"type": "response.created", "response": {"id": id}}));
    let speaks = |id: &str| {
        cloud.push(
            json!({"type": "response.output_audio.delta", "response_id": id,
            "item_id": id, "content_index": 0, "delta": STANDARD.encode(vec![1u8; 8_000])}),
        );
        cloud.push(json!({"type": "response.done", "response": {"id": id, "status": "completed"}}));
    };
    begins("r1");
    std::thread::sleep(Duration::from_millis(100));
    let kept = the_agent_hangs_up(&host, &mut caller, "Bye now!", |caller, _| {
        assert!(wait_until(WAIT, || cancelled(&cloud, "r1")));
        let before = played(&caller.heard);
        let words = "I'll do that.";
        cloud.push(
            json!({"type": "response.output_audio_transcript.done", "response_id": "r1",
            "item_id": "r1", "content_index": 0, "transcript": words}),
        );
        cloud.calls("r1", "ask", r#"{"question": "Do it?"}"#);
        speaks("r1");
        begins("r2");
        assert!(wait_until(WAIT, || cancelled(&cloud, "r2")));
        speaks("r2");
        assert_eq!(hears_us_after(caller, before), 0);
        assert!(!hung_up_on(&cloud, RANG), "they hadn't heard it");
        cloud.they_say("wait", "Wait!");
    });
    assert_eq!(kept["status"], "error", "{kept}");
    // What it asked meanwhile went to nobody, and it knows.
    assert!(wait_until(WAIT, || output_of(&cloud, "r1").len() == 1));
    assert!(output_of(&cloud, "r1")[0].contains("nobody got it"));
    // The line is open, so the model talks again, and knows what the agent was after.
    let knows = || {
        let told = cloud.told(3);
        told.iter().any(|i| i.to_string().contains("wanted to end"))
    };
    assert!(wait_until(WAIT, knows));
    cloud.says("r3", "Go on.", 1);
    cloud.done("r3", "completed");
    hears_it_out(&mut caller, "talk:r3");
    assert!(!cancelled(&cloud, "r3"));
    let ended = the_agent_hangs_up(&host, &mut caller, "Goodbye.", hears_it_out);
    assert_eq!(ended["status"], "ok", "{ended}");
    // Nobody heard what was called off, and nobody is asked for it.
    caller.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    let (inbound, said) = texts(&host);
    assert_eq!(inbound["idempotency_key"], "voice:over:CA-IN");
    assert!(!said[1].contains("I'll do that."), "{said:?}");
    assert!(said[1].contains("You: Go on."), "{said:?}");
    sense.stop();
}

/// The model answers them by itself, so nobody hears a silence.
#[test]
fn a_call_the_voice_holds_goes_on_while_the_host_is_away() {
    let talks = |bridge: &mut BridgeConfig| bridge.talks = true;
    let ((cloud, host, sense, _audio), doors) = phone_line_and_connector(true, None, talks);
    let mut caller = they_ring(&cloud, &host, &sense);
    host_goes(&sense, &host, &doors, 1000);
    assert!(!caller.closed_within(Duration::from_secs(7)));
    cloud.they_say("late", "Are you there?");
    cloud.says("r1", "I am.", 1);
    cloud.done("r1", "completed");
    hears_it_out(&mut caller, "talk:r1");
    MockHost::refuse_next(&doors, 0);
    caller.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    assert!(caller.closed());
    sense.client().connect_now();
    let (_, said) = texts(&host);
    assert!(said[1].contains("You: I am."), "{said:?}");
    sense.stop();
}

#[test]
fn a_voice_that_stops_says_first_what_was_said() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let _caller = they_ring(&cloud, &host, &sense);
    cloud.they_say("late", "Tell Sam I'm late.");
    cloud.says("r1", "I will.", 1);
    std::thread::sleep(Duration::from_millis(200));
    sense.stop();
    let (inbound, said) = texts(&host);
    assert_eq!(inbound["idempotency_key"], "voice:over:CA-IN");
    assert!(
        said[0].contains("your voice sense was stopping"),
        "{said:?}"
    );
    let words = format!("You: {GREETING}\nThey: Tell Sam I'm late.\nYou: I will.");
    assert_eq!(said[1..], [words]);
    no_inbound(&host, Duration::from_millis(300));
}

/// A restart brings the daemon back before it stops the voice, which can still be waiting to try it
/// again.
#[test]
fn a_voice_that_stops_does_not_wait_to_reach_a_host_that_is_back() {
    let talks = |bridge: &mut BridgeConfig| bridge.talks = true;
    let ((cloud, host, sense, _audio), connector) = phone_line_and_connector(true, None, talks);
    let _caller = they_ring(&cloud, &host, &sense);
    cloud.they_say("late", "Tell Sam I'm late.");
    MockHost::refuse_next(&connector, 5);
    host.drop_connection();
    let tries = || sense.client().counters().get("reconnects").copied();
    assert!(wait_until(WAIT, || tries() >= Some(6)), "{:?}", tries());
    // It waits four seconds now, and a voice that stops only three.
    sense.stop();
    let (inbound, said) = texts(&host);
    assert_eq!(inbound["idempotency_key"], "voice:over:CA-IN");
    assert!(said[1].contains("Tell Sam I'm late."), "{said:?}");
}

/// The same restart, and the call ended while the host was away.
#[test]
fn a_call_that_ended_while_the_host_was_away_is_told_of_before_the_voice_stops() {
    let talks = |bridge: &mut BridgeConfig| bridge.talks = true;
    let ((cloud, host, sense, _audio), connector) = phone_line_and_connector(true, None, talks);
    let mut caller = they_ring(&cloud, &host, &sense);
    cloud.they_say("late", "Tell Sam I'm late.");
    // The sense has it.
    std::thread::sleep(Duration::from_millis(200));
    MockHost::refuse_next(&connector, 5);
    host.drop_connection();
    caller.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    let tries = || sense.client().counters().get("reconnects").copied();
    assert!(wait_until(WAIT, || tries() >= Some(6)), "{:?}", tries());
    sense.stop();
    let (inbound, said) = texts(&host);
    assert_eq!(inbound["idempotency_key"], "voice:over:CA-IN");
    assert!(said[1].contains("Tell Sam I'm late."), "{said:?}");
}

#[test]
fn what_is_still_held_for_the_agent_goes_to_it_when_the_sense_stops() {
    let (cloud, host, sense, _audio) = phone_line();
    let _callee = they_pick_up(&host, &sense);
    cloud.has_read(3);
    cloud.they_say("hello", "Good evening, the Harbour Cafe.");
    // The sense has it, and waits for the opening to be over.
    no_inbound(&host, Duration::from_millis(200));
    sense.stop();
    let (_, said) = texts(&host);
    let said = said.join(" ");
    assert!(
        said.contains("Good evening, the Harbour Cafe.") && said.contains("The line has ended"),
        "{said}"
    );
}

/// What they said over the opening is still being written down as it ends.
#[test]
fn an_answer_over_the_opening_is_not_lost_when_the_sense_stops() {
    let (cloud, host, sense, _audio) = phone_line();
    let listen = sense.local_addr().unwrap();
    let mut callee = they_pick_up(&host, &sense);
    cloud.they_say("hello", "Harbour Cafe.");
    assert!(callee.hear_until(|h| heard_mark(h, "open:CA-OUT1")));
    cloud.starts_talking("answer");
    cloud.stops_talking("answer");
    std::thread::sleep(Duration::from_millis(200));
    hears_it_out(&mut callee, "open:CA-OUT1");
    let stopping = std::thread::spawn(move || sense.stop());
    assert!(!callee.closed_within(Duration::from_millis(300)));
    place_call(&host, "late", json!({"to": "+15550177"}));
    let late = frames(&host, &[method::ACTION_RESULT]).remove(method::ACTION_RESULT);
    assert_eq!(late.unwrap()["error"]["code"], code::TERMINAL);
    assert_eq!(placed_calls(&cloud).len(), 1);
    cloud.writes_down("answer", "For two? Yes.");
    assert!(callee.closed());
    hears_sorry_at(listen, &format!("http://{listen}"), "CA-OUT1");
    stopping.join().unwrap();
    let (_, said) = texts(&host);
    assert!(said.join(" ").contains("For two? Yes."), "{said:?}");
}

/// The daemon is stopped while the voice may hold calls: a caller is greeted, then told, and the
/// agent still gets each call from its start to its end, though an update stops the voice too.
#[test]
fn a_caller_the_voice_would_hold_is_told_when_the_host_is_away_and_the_call_is_kept_whole() {
    let talks = |bridge: &mut BridgeConfig| bridge.talks = true;
    let ((cloud, host, sense, audio), connector) = phone_line_and_connector(true, None, talks);
    cloud.has_read(1);
    let listen = sense.local_addr().unwrap();
    MockHost::refuse_next(&connector, 1000);
    host.drop_connection();
    assert!(wait_until(WAIT, || !sense
        .client()
        .wait_connected(Duration::ZERO)));

    let mut caller = dial_in_local(listen, "CA-DOWN");
    hears_it_out(&mut caller, "open:CA-DOWN");
    assert!(caller.closed_within(Duration::from_secs(10)));
    // This one doesn't wait for that, and the voice stops before the host is back.
    let mut caller = dial_in_local(listen, "CA-GONE");
    hears_it_out(&mut caller, "open:CA-GONE");
    caller.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    assert!(caller.closed());
    // And this one is still on the line as it stops.
    let mut caller = dial_in_local(listen, "CA-STAYS");
    hears_it_out(&mut caller, "open:CA-STAYS");

    let messages = |call: &str| -> Vec<Value> {
        let file = std::fs::read(audio.path().join("unreached").join(call));
        file.ok()
            .and_then(|file| serde_json::from_slice(&file).ok())
            .unwrap_or_default()
    };
    let stopping = std::thread::spawn(move || sense.stop());
    assert!(wait_until(WAIT, || messages("CASTAYS.json").len() == 2));
    assert!(caller.closed());
    hears_sorry_at(listen, &format!("http://{listen}"), "CA-STAYS");
    stopping.join().unwrap();

    let kept = |call: &str| {
        let messages = messages(call);
        let keys = messages.iter().map(|m| m["idempotency_key"].as_str());
        keys.map(|key| key.unwrap().to_string()).collect::<Vec<_>>()
    };
    // Nobody hung up on the agent here, and it isn't told so.
    let over = messages("CADOWN.json").pop().unwrap().to_string();
    assert!(over.contains("you couldn't be reached"), "{over}");
    assert_eq!(
        kept("CASTAYS.json"),
        ["voice:connected:CA-STAYS", "voice:over:CA-STAYS"]
    );
    assert_eq!(
        kept("CADOWN.json"),
        [
            "voice:connected:CA-DOWN",
            "voice:unreached:CA-DOWN",
            "voice:over:CA-DOWN"
        ]
    );
    assert_eq!(
        kept("CAGONE.json"),
        ["voice:connected:CA-GONE", "voice:over:CA-GONE"]
    );
}

#[test]
fn what_cannot_be_said_on_a_call_is_kept_from_the_model() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    // Only a sense that says it takes cards is sent one, and can say that nobody saw it.
    let hello = host.handshakes.lock().unwrap().try_recv().unwrap();
    assert!(hello.capabilities.composed_ui);
    let _caller = they_ring(&cloud, &host, &sense);
    cloud.calls("r1", "ask", r#"{"question": "What does it run?"}"#);
    texts(&host);
    let mut card = outbound(&host, RANG, &turn_key("ask:CA-IN:q1", 1), "Approval needed");
    card.composed_ui = serde_json::from_value(json!({"title": "Approval needed", "body": "",
        "facts": [], "actions": []}))
    .unwrap();
    assert!(host.push(method::OUTBOUND, &card, Some(1)));
    let refused = recv_response(&host, 1, WAIT).unwrap_err();
    assert!(!refused.is_retryable() && !refused.is_call_ended());
    assert!(refused.message.contains("approve"), "{refused}");
    // They aren't left waiting for it.
    let asked = || cloud.frames_of("response.create").len();
    assert!(wait_until(WAIT, || asked() == 1));
    let told = output_of(&cloud, "r1");
    assert!(
        told[0].contains("can't be settled on this call"),
        "{told:?}"
    );
    cloud.says("r2", "I can't do that on the phone.", 1);
    cloud.done("r2", "completed");
    // What the turn still writes is known for what they asked.
    let text = "This:\n```\nrm -r build\n```\nThat's all.";
    the_agent_writes(&host, 2, &turn_key("ask:CA-IN:q1", 2), text);
    let told = cloud.told(3).remove(2).to_string();
    assert!(
        told.contains("That's all.") && !told.contains("rm -r"),
        "{told}"
    );
    assert!(told.contains("What does it run?"), "{told}");
    sense.stop();
}

/// The host has had the message that they rang, under its own key, so a second one there is lost.
#[test]
fn a_stranger_turned_away_during_the_greeting_is_heard_of_again() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    host.accepts.store(false, Ordering::SeqCst);
    cloud.has_read(1);
    let mut caller = dial_in_local(sense.local_addr().unwrap(), RANG);
    let (inbound, _) = texts(&host);
    assert_eq!(inbound["idempotency_key"], "voice:connected:CA-IN");
    std::thread::sleep(Duration::from_millis(300));
    hears_it_out(&mut caller, "open:CA-IN");
    // They say nothing, and nobody is talking to them.
    let (inbound, said) = texts(&host);
    assert_ne!(inbound["idempotency_key"], "voice:connected:CA-IN");
    assert!(said[0].contains("said nothing"), "{said:?}");
    assert!(cloud.frames_of("response.create").is_empty());
    sense.stop();
}

/// An agent that has sent a word first sends its answer the same way, and writes nothing after.
#[test]
fn an_answer_sent_as_a_message_lets_the_next_question_through() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut caller = they_ring(&cloud, &host, &sense);
    cloud.they_say("when", "When is dinner?");
    cloud.calls("r1", "ask", r#"{"question": "When is dinner?"}"#);
    texts(&host);
    let own = "tool:send_message:voice_pstn:CA-IN:call-1:digest";
    the_agent_writes(&host, 1, own, "At eight.");
    asked_at_once(&cloud, 1);
    cloud.says("r2", "It's at eight.", 1);
    cloud.calls("r2", "ask", r#"{"question": "Who is coming?"}"#);
    cloud.done("r2", "completed");
    hears_it_out(&mut caller, "talk:r2");
    let (inbound, _) = texts(&host);
    assert_eq!(inbound["idempotency_key"], "voice:ask:CA-IN:q2");
    assert!(output_of(&cloud, "r2").is_empty());
    sense.stop();
}

/// The next message to a host that answers none by itself.
fn next_message(host: &MockHost) -> (u64, Value) {
    match host.recv_method(method::INBOUND, WAIT) {
        Some(Frame::Request { id, params, .. }) => (id, params),
        other => panic!("no inbound: {other:?}"),
    }
}

/// Only a host that says so turns them away: one that fails has said nothing about them.
#[test]
fn a_host_that_fails_on_a_question_does_not_turn_the_caller_away() {
    let (cloud, host, sense, _audio) = phone_line_to(false, None, |bridge| bridge.talks = true);
    cloud.has_read(1);
    let mut caller = dial_in_local(sense.local_addr().unwrap(), RANG);
    host.answer(
        next_message(&host).0,
        &json!({"accepted": true, "duplicate": false}),
    );
    hears_it_out(&mut caller, "open:CA-IN");
    assert!(wait_until(WAIT, || answers_by_itself(&cloud)));
    cloud.they_say("when", "When is dinner?");
    cloud.calls("r1", "ask", r#"{"question": "When is dinner?"}"#);
    let (id, message) = next_message(&host);
    assert_eq!(message["idempotency_key"], "voice:ask:CA-IN:q1");
    host.answer(id, &json!("it broke"));
    std::thread::sleep(Duration::from_millis(300));
    assert!(answers_by_itself(&cloud), "the model lost the call");
    assert!(wait_until(WAIT, || output_of(&cloud, "r1").len() == 1));
    assert!(output_of(&cloud, "r1")[0].contains("didn't get through"));
    let before = played(&caller.heard);
    cloud.says("r2", "I'm still here.", 1);
    cloud.done("r2", "completed");
    hears_it_out(&mut caller, "talk:r2");
    assert_eq!(played(&caller.heard) - before, 8_000);
    sense.stop();
}

/// It fails after the greeting, and whoever rang waits for somebody to speak.
#[test]
fn a_caller_the_host_failed_on_is_heard_of_again() {
    let (cloud, host, sense, _audio) = phone_line_to(false, None, |bridge| bridge.talks = true);
    cloud.has_read(1);
    let mut caller = dial_in_local(sense.local_addr().unwrap(), RANG);
    let (id, _) = next_message(&host);
    hears_it_out(&mut caller, "open:CA-IN");
    std::thread::sleep(Duration::from_millis(100));
    host.answer(id, &json!("it broke"));
    let (_, message) = next_message(&host);
    assert_eq!(message["idempotency_key"], "voice:greeted:CA-IN");
    // The agent speaks for itself from here.
    the_agent_writes(&host, 1, "out:x:1", "Hello, who is this?");
    assert!(caller.hear_until(|h| heard_mark(h, "resp:out:x:1")));
    assert!(!answers_by_itself(&cloud));
    sense.stop();
}

/// Without a speech model the Realtime model says them, and its socket can be down just then.
#[test]
fn last_words_asked_for_while_the_model_is_away_are_said_once_it_is_back() {
    let (cloud, host, sense, _audio) = phone_line_with(|bridge| {
        bridge.talks = true;
        bridge.speech_model = None;
    });
    let mut caller = dial_in_local(sense.local_addr().unwrap(), RANG);
    texts(&host);
    hears_it_out(&mut caller, "open:CA-IN");
    assert!(wait_until(WAIT, || answers_by_itself(&cloud)));
    let (entered, reached) = mpsc::channel();
    let (go, release) = mpsc::channel();
    *cloud.handshake.lock().unwrap() = Some(HeldHandshake { entered, release });
    cloud.drop_now.store(true, Ordering::SeqCst);
    reached.recv_timeout(WAIT).unwrap();
    std::thread::scope(|scope| {
        let args = json!({"call_id": RANG, "last_words": "Goodbye, Sam."});
        let end = scope.spawn(|| act(&host, "end", ActionName::VoiceEndCall, args));
        std::thread::sleep(Duration::from_millis(300));
        go.send(()).unwrap();
        let last = |h: &[Value]| {
            let marks = of_event(h, "mark").into_iter();
            let mut names = marks.filter_map(|m| m["mark"]["name"].as_str());
            names.find(|n| n.starts_with("last:")).map(str::to_string)
        };
        assert!(caller.hear_until(|h| last(h).is_some()), "no last words");
        let mark = last(&caller.heard).unwrap();
        hears_it_out(&mut caller, &mark);
        assert_eq!(end.join().unwrap()["status"], "ok");
    });
    assert!(hung_up_on(&cloud, RANG));
    sense.stop();
}

/// What they said right before is still being written down, or is even still being said.
#[test]
fn a_voice_that_stops_waits_for_their_last_words() {
    for talks_on in [false, true] {
        let (cloud, host, sense, _audio) = a_line_that_talks();
        let _caller = they_ring(&cloud, &host, &sense);
        cloud.starts_talking("late");
        if !talks_on {
            cloud.stops_talking("late");
        }
        // The sense has heard that they began.
        std::thread::sleep(Duration::from_millis(200));
        std::thread::scope(|scope| {
            scope.spawn(|| sense.stop());
            std::thread::sleep(Duration::from_millis(300));
            let commits = || cloud.frames_of("input_audio_buffer.commit").len();
            assert_eq!(commits(), 0);
            // Nobody waits for the end of a long sentence.
            assert!(!talks_on || wait_until(WAIT, || commits() == 1));
            cloud.writes_down("late", "Tell Sam I'm late.");
        });
        let (_, said) = texts(&host);
        let words = format!("You: {GREETING}\nThey: Tell Sam I'm late.");
        assert_eq!(said[1..], [words]);
    }
}

/// A restart ends the process with a signal, as `launchctl` does.
#[cfg(unix)]
#[test]
fn a_voice_told_to_stop_by_a_signal_says_first_what_was_said() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--nocapture", "--exact"])
        .arg("media_plane::a_call_until_a_signal")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let said = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut said = said.map_while(Result::ok);
    let up = said.any(|line| line.contains("the call is on"));
    let pid = child.id().to_string();
    let killed = Command::new("/bin/kill").args(["-TERM", &pid]).status();
    let over = said.find(|line| line.contains("voice:over:CA-IN"));
    let ended = child.wait().unwrap();
    assert!(up && killed.unwrap().success());
    let over = over.expect("the host never heard what was said");
    assert!(over.contains("Tell Sam I'm late."), "{over}");
    assert_eq!(ended.signal(), Some(15), "{ended}");
}

#[cfg(unix)]
#[test]
#[ignore = "child-process helper; run by the test above"]
fn a_call_until_a_signal() {
    let (cloud, host, sense, _audio) = phone_line_to(false, None, |bridge| bridge.talks = true);
    let caller = std::thread::scope(|scope| {
        let rings = scope.spawn(|| {
            cloud.has_read(1);
            let mut caller = dial_in_local(sense.local_addr().unwrap(), RANG);
            hears_it_out(&mut caller, "open:CA-IN");
            caller
        });
        let accepts = json!({"accepted": true, "duplicate": false});
        host.answer(next_message(&host).0, &accepts);
        rings.join().unwrap()
    });
    cloud.they_say("late", "Tell Sam I'm late.");
    std::thread::sleep(Duration::from_millis(200));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let (id, message) = next_message(&host);
            println!("{message}");
            host.answer(id, &json!({"accepted": true, "duplicate": false}));
        });
        // Nobody is left to wait for if the signal never comes.
        let shutdown = Arc::clone(sense.handler());
        scope.spawn(move || {
            std::thread::sleep(WAIT);
            ouro_sense_sdk::SenseHandler::shutdown(&*shutdown, "test");
        });
        // Before it listens, the signal would end it with nothing said.
        sense.run_and_say(|| println!("the call is on"));
    });
    drop(caller);
}

/// They've asked something and heard that it's being checked.
fn they_wait_for_an_answer(cloud: &FakeCloud, host: &MockHost, caller: &mut TwilioPeer) {
    cloud.they_say("when", "When is dinner?");
    cloud.says("r1", "One moment, let me check.", 1);
    cloud.calls("r1", "ask", r#"{"question": "When is dinner?"}"#);
    cloud.done("r1", "completed");
    hears_it_out(caller, "talk:r1");
    let (inbound, _) = texts(host);
    assert_eq!(inbound["idempotency_key"], "voice:ask:CA-IN:q1");
}

fn hears_last_words(h: &[Value]) -> Option<String> {
    let marks = of_event(h, "mark").into_iter();
    let mut names = marks.filter_map(|m| m["mark"]["name"].as_str());
    names.find(|n| n.starts_with("last:")).map(str::to_string)
}

/// The model has the answer and hasn't begun to say it.
#[test]
fn the_agent_hangs_up_only_once_its_answer_is_heard() {
    for last_words in [None, Some("Goodbye.")] {
        let (cloud, host, sense, _audio) = a_line_that_talks();
        let mut caller = they_ring(&cloud, &host, &sense);
        they_wait_for_an_answer(&cloud, &host, &mut caller);
        the_agent_writes(&host, 1, &turn_key("ask:CA-IN:q1", 1), "At eight.");
        std::thread::scope(|scope| {
            let args = json!({"call_id": RANG, "last_words": last_words});
            let end = scope.spawn(|| act(&host, "end", ActionName::VoiceEndCall, args));
            let early = |h: &[Value]| hears_last_words(h).is_some() || hung_up_on(&cloud, RANG);
            assert!(!caller.hear_within(Duration::from_millis(500), early));
            assert!(!hung_up_on(&cloud, RANG), "they hadn't heard the answer");
            cloud.says("r2", "It's at eight.", 1);
            cloud.done("r2", "completed");
            assert!(caller.hear_until(|h| heard_mark(h, "talk:r2")));
            assert!(!cancelled(&cloud, "r2") && !hung_up_on(&cloud, RANG));
            hears_it_out(&mut caller, "talk:r2");
            if last_words.is_some() {
                assert!(caller.hear_until(|h| hears_last_words(h).is_some()));
                let mark = hears_last_words(&caller.heard).unwrap();
                hears_it_out(&mut caller, &mark);
            }
            assert_eq!(end.join().unwrap()["status"], "ok");
        });
        assert!(hung_up_on(&cloud, RANG));
        sense.stop();
    }
}

/// The line is to drop as soon as they've heard the model's goodbye.
#[test]
fn an_answer_that_comes_as_they_hear_the_goodbye_is_heard_too() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut caller = they_ring(&cloud, &host, &sense);
    they_wait_for_an_answer(&cloud, &host, &mut caller);
    cloud.they_say("bye", "I have to go.");
    cloud.says("r2", "Goodbye!", 1);
    cloud.calls("r2", "hang_up", "{}");
    cloud.done("r2", "completed");
    assert!(wait_until(WAIT, || output_of(&cloud, "r2").len() == 1));
    hears_it_out(&mut caller, "talk:r2");
    cloud.says("r3", "It's been asked. Goodbye!", 1);
    cloud.calls("r3", "hang_up", "{}");
    cloud.done("r3", "completed");
    assert!(caller.hear_until(|h| heard_mark(h, "talk:r3")));
    the_agent_writes(&host, 1, &turn_key("ask:CA-IN:q1", 1), "At eight.");
    hears_it_out(&mut caller, "talk:r3");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!hung_up_on(&cloud, RANG), "they hadn't heard the answer");
    assert!(output_of(&cloud, "r3")[0].contains("still open"));
    cloud.says("r4", "It's at eight. Goodbye!", 1);
    cloud.done("r4", "completed");
    hears_it_out(&mut caller, "talk:r4");
    cloud.calls("r5", "hang_up", "{}");
    assert!(wait_until(WAIT, || hung_up_on(&cloud, RANG)));
    sense.stop();
}

/// The agent asks to hang up and is let; what comes of it is `came_of`'s.
fn wants_to_hang_up(host: &MockHost, id: &str, last_words: Value) {
    let req = ActionRequest {
        meta: host.meta(),
        request_id: id.into(),
        action: ActionName::VoiceEndCall,
        args: json!({"call_id": RANG, "last_words": last_words}),
        deadline: now_ms() + 60_000,
    };
    assert!(host.push(method::ACTION_REQUEST, &req, None));
    let allowed = ActionAuthorize {
        meta: host.meta(),
        request_id: id.into(),
        decision: Decision::Granted,
        approval_digest: Some(req.digest()),
        expires_at: now_ms() + 60_000,
    };
    assert!(host.push(method::ACTION_AUTHORIZE, &allowed, None));
}

fn came_of(host: &MockHost, within: Duration) -> Value {
    match host.recv_method(method::ACTION_RESULT, within) {
        Some(Frame::Notification { params, .. }) => params,
        _ => panic!("nothing came of the action"),
    }
}

/// The voice never says what it was told. Told so, the agent can go all the same.
#[test]
fn a_voice_that_never_says_the_answer_does_not_hold_the_line_for_ever() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut caller = they_ring(&cloud, &host, &sense);
    they_wait_for_an_answer(&cloud, &host, &mut caller);
    the_agent_writes(&host, 1, &turn_key("ask:CA-IN:q1", 1), "At eight.");
    let ends = |id: &str, last_words: Value| {
        wants_to_hang_up(&host, id, last_words);
        came_of(&host, WAIT)
    };
    let kept = ends("first", json!("Goodbye."));
    assert_eq!(kept["status"], "error", "{kept}");
    let why = kept["error"]["message"].as_str().unwrap();
    assert!(why.contains("may not have heard what came of \"When is dinner?\""));
    assert!(!hung_up_on(&cloud, RANG) && hears_last_words(&caller.heard).is_none());
    assert_eq!(ends("second", Value::Null)["status"], "ok");
    assert!(hung_up_on(&cloud, RANG));
    caller.send(&json!({"event": "stop", "streamSid": "MZ1"}));
    let (_, said) = texts(&host);
    assert!(said[0].contains("They may not have heard"), "{said:?}");
    sense.stop();
}

/// What the agent writes as its last words are said would go unheard, unless the call goes on.
#[test]
fn a_reply_during_the_agents_last_words_is_not_taken_as_heard() {
    let (cloud, host, sense, _audio) = a_line_that_talks();
    let mut caller = they_ring(&cloud, &host, &sense);
    they_wait_for_an_answer(&cloud, &host, &mut caller);
    let key = turn_key("ask:CA-IN:q1", 1);
    let reply = outbound(&host, RANG, &key, "At eight.");
    wants_to_hang_up(&host, "end", json!("Bye now!"));
    assert!(caller.hear_until(|h| hears_last_words(h).is_some()));
    assert!(host.push(method::OUTBOUND, &reply, Some(1)));
    assert!(recv_response(&host, 1, WAIT).unwrap_err().is_retryable());
    cloud.they_say("wait", "Wait!");
    let kept = came_of(&host, WAIT);
    assert_eq!(kept["status"], "error", "{kept}");
    // The host sends it again.
    the_agent_writes(&host, 2, &key, "At eight.");
    assert!(wait_until(WAIT, || output_of(&cloud, "r1") == ["At eight."]));
    sense.stop();
}
