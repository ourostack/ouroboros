//! The Twilio Media Streams websocket at `/media-stream`. One polling loop per call reads
//! Twilio's frames (`start`, `media`, `dtmf`, `mark`, `stop`) and writes what the media actuator
//! queued for the caller (reply audio, `mark`, `clear`, DTMF tones), so neither direction waits
//! on the other.

use crate::handler::{CallLeg, ModelEvents, VoiceHandler};
use crate::http::{HttpRequest, HttpResponse, write_response};
use crate::realtime::handle_realtime_event;
use crate::server::ServerState;
use crate::twilio::{MediaFrameOutcome, process_media_stream_frame};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ouro_sense_sdk::polled::PolledStream;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent};
use ouro_sense_sdk::{SenseClient, now_ms};
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::io::Write;
use std::net::TcpStream;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tungstenite::protocol::{Role, WebSocketConfig};
use tungstenite::{Error, Message, WebSocket};

/// How long one read waits before the loop turns to the caller-bound queue.
pub const POLL: Duration = Duration::from_millis(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_FRAME: usize = 1024 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// The `Sec-WebSocket-Accept` answer to a client's `Sec-WebSocket-Key`.
pub fn websocket_accept(key: &str) -> String {
    let mut sha = Sha1::new();
    sha.update(key.trim().as_bytes());
    sha.update(WS_GUID.as_bytes());
    STANDARD.encode(sha.finalize())
}

/// The model leg's events for one call, handed to the sense's handler and host client. Weak, so
/// a leg that outlives its call keeps nothing alive.
struct CallEvents {
    handler: Weak<VoiceHandler>,
    client: Weak<SenseClient>,
}

impl ModelEvents for CallEvents {
    fn on_model_event(&self, call_id: &str, event: &Value) {
        if let Some(handler) = self.handler.upgrade() {
            let client = self.client.upgrade();
            handle_realtime_event(call_id, event, &handler, client.as_ref(), now_ms());
        }
    }

    fn on_link_dropped(&self, call_id: &str) {
        if let Some(handler) = self.handler.upgrade() {
            let _ = handler.on_realtime_socket_drop(call_id, now_ms());
        }
    }

    fn on_link_restored(&self, call_id: &str) {
        if let Some(handler) = self.handler.upgrade() {
            handler.on_realtime_reconnected(call_id);
        }
    }

    fn catch_up(&self, call_id: &str) -> Vec<Value> {
        let handler = self.handler.upgrade();
        handler.map_or_else(Vec::new, |handler| handler.catch_up(call_id))
    }

    fn on_link_lost(&self, call_id: &str) {
        if let Some(handler) = self.handler.upgrade() {
            handler.talk_lost(call_id);
        }
    }

    fn talk_session(&self, call_id: &str) -> Option<Value> {
        self.handler.upgrade()?.talk_session(call_id)
    }
}

/// Upgrades the connection and runs the call's media stream until Twilio stops it or the socket
/// closes. The call ends and the actuator lets go of it either way, before the stream closes.
pub(crate) fn serve(req: &HttpRequest, mut stream: TcpStream, leftover: Vec<u8>, st: &ServerState) {
    let Some(key) = req.header("Sec-WebSocket-Key") else {
        let _ = write_response(
            &mut stream,
            &HttpResponse::text(400, "missing websocket key"),
        );
        return;
    };
    let accept = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        websocket_accept(key)
    );
    if stream.write_all(accept.as_bytes()).is_err() {
        return;
    }
    let _ = stream.set_read_timeout(Some(POLL));
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    let cfg = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME));
    let mut ws = WebSocket::from_partially_read(
        PolledStream::new(stream),
        leftover,
        Role::Server,
        Some(cfg),
    );
    let (to_caller, outbox) = mpsc::channel::<Value>();
    let mut active: Option<String> = None;
    let mut attached: Option<String> = None;
    // A network that goes away without a word closes nothing, and the call would stay on for good.
    // Any live socket answers a ping, so that is what decides.
    let mut heard = Instant::now();
    let mut pinged = false;
    let mut we_ended_it = false;
    loop {
        if let Some(call_id) = &attached {
            st.handler.open_when_due(&st.client, call_id);
            st.handler.talk_when_due(call_id);
        }
        if !drain(&mut ws, &outbox) {
            break;
        }
        // Once the stream closes, Twilio tells the caller and hangs up. That needs no host.
        let given_up = active.as_deref();
        if let Some(told) = given_up.and_then(|id| st.handler.give_up(&st.client, id)) {
            st.telemetry.emit(
                TelemetryEvent::new("sense_voice", "host_out_of_reach", Level::Error, now_ms())
                    .attr("call_id", told.conversation_id.as_str())
                    .attr("stopping", st.handler.is_stopping()),
            );
            st.handler.deliver(&st.client, &told);
            we_ended_it = true;
            break;
        }
        if active
            .as_deref()
            .is_some_and(|id| st.handler.stops_talk(id))
        {
            we_ended_it = true;
            break;
        }
        if st.handler.out_of_time() || (active.is_none() && st.handler.is_stopping()) {
            break;
        }
        let frame = match ws.read() {
            Ok(frame) => frame,
            Err(e) if would_block(&e) => {
                let quiet = heard.elapsed();
                if !pinged && quiet > st.cfg.line_wait {
                    pinged = true;
                    if ws.send(Message::Ping(Default::default())).is_err() {
                        break;
                    }
                } else if quiet > 2 * st.cfg.line_wait {
                    if let Some(call_id) = &active {
                        st.telemetry.emit(
                            TelemetryEvent::new("sense_voice", "line_lost", Level::Warn, now_ms())
                                .attr("call_id", call_id.as_str()),
                        );
                        st.handler.talk_lost(call_id);
                    }
                    break;
                }
                continue;
            }
            Err(_) => break,
        };
        heard = Instant::now();
        pinged = false;
        let text = match frame {
            Message::Text(text) => text,
            Message::Close(_) => break,
            _ => continue,
        };
        let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) else {
            continue;
        };
        if frame["event"] == "stop"
            && let Some(call_id) = &active
        {
            st.handler.hand_over(&st.client, call_id);
        }
        let mut inbound = None;
        let outcome = process_media_stream_frame(
            &frame,
            &st.cfg,
            &st.pending,
            &st.handler,
            |message| inbound = Some(message),
            &mut active,
            now_ms(),
        );
        match outcome {
            MediaFrameOutcome::Admitted {
                call_id,
                stream_sid,
            } => {
                let leg = CallLeg {
                    call_id: call_id.clone(),
                    stream_sid,
                    to_caller: to_caller.clone(),
                    events: Arc::new(CallEvents {
                        handler: Arc::downgrade(&st.handler),
                        client: Arc::downgrade(&st.client),
                    }),
                };
                // Before the model is reached, which takes a moment a stopping sense must wait for.
                st.handler.line_open(&call_id);
                if let Err(e) = st.handler.attach_media(leg) {
                    st.telemetry.emit(
                        TelemetryEvent::new(
                            "sense_voice",
                            "media_attach_failed",
                            Level::Error,
                            now_ms(),
                        )
                        .attr("call_id", call_id.as_str())
                        .attr("error", e.message.as_str()),
                    );
                    st.handler.talk_lost(&call_id);
                    break;
                }
                attached = Some(call_id.clone());
                st.telemetry.emit(
                    TelemetryEvent::new("sense_voice", "call_connected", Level::Info, now_ms())
                        .attr("call_id", call_id.as_str()),
                );
            }
            MediaFrameOutcome::Rejected(reason) => {
                st.telemetry.emit(
                    TelemetryEvent::new(
                        "sense_voice",
                        "media_stream_rejected",
                        Level::Warn,
                        now_ms(),
                    )
                    .attr("reason", reason),
                );
                break;
            }
            MediaFrameOutcome::Ended { .. } => break,
            _ => {}
        }
        // The host can reply immediately, so never tell it to speak before attach succeeds.
        if let Some(message) = inbound {
            st.handler.deliver(&st.client, &message);
        }
    }
    // End the call before the socket closes, so a stream the sense closes is never seen
    // closed while the call still counts as active.
    if let Some(call_id) = active.take() {
        st.handler.hand_over(&st.client, &call_id);
        st.handler.end_call(&call_id);
    }
    if let Some(call_id) = attached {
        st.handler.wait_written(&call_id);
        st.handler.detach_media(&call_id);
        if !we_ended_it {
            st.handler.line_over(&call_id);
        }
    }
    let _ = ws.close(None);
    let _ = ws.flush();
}

/// Writes everything queued for the caller. `false` when the socket is gone.
fn drain(ws: &mut WebSocket<PolledStream>, outbox: &Receiver<Value>) -> bool {
    let mut wrote = false;
    while let Ok(frame) = outbox.try_recv() {
        if ws.write(Message::text(frame.to_string())).is_err() {
            return false;
        }
        wrote = true;
    }
    !wrote || ws.flush().is_ok()
}

/// The read timed out or was interrupted; neither means the socket closed.
pub(crate) fn would_block(e: &Error) -> bool {
    matches!(e, Error::Io(io) if matches!(
        io.kind(),
        std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::Interrupted
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    #[test]
    fn interrupted_reads_are_not_closed_connections() {
        for kind in [
            ErrorKind::WouldBlock,
            ErrorKind::TimedOut,
            ErrorKind::Interrupted,
        ] {
            assert!(would_block(&Error::Io(kind.into())));
        }
        for kind in [
            ErrorKind::UnexpectedEof,
            ErrorKind::ConnectionReset,
            ErrorKind::BrokenPipe,
        ] {
            assert!(!would_block(&Error::Io(kind.into())));
        }
        assert!(!would_block(&Error::ConnectionClosed));
        assert!(!would_block(&Error::AlreadyClosed));
    }
}
