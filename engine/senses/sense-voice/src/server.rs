//! HTTP routes: Twilio call webhooks (`/incoming`, `/stream-ended`, and `/call-status` for calls
//! the sense placed), the Twilio Media Streams websocket at `/media-stream`,
//! `/health`, and strictly path-confined, token-authenticated `/audio/<call_id>/<file>` serving.

use crate::handler::VoiceHandler;
use crate::http::{HttpListener, HttpRequest, HttpResponse, HttpService};
use crate::twilio::{
    ROUTE_PROBE_FIELD, admit_incoming_call, is_outbound, parse_form_urlencoded,
    stream_failure_twiml, verify_twilio_signature,
};
use crate::{TRANSPORT_PSTN, VoiceConfig};
use ouro_sense_sdk::accept::finish_refusal;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{HealthStatus, SenseClient, now_ms, random_token_hex};
use ouro_voice_sense::auth::PendingCallRegistry;
use ouro_voice_sense::media::{MediaError, handle_audio};
use serde_json::{Value, json};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;

const MAX_BODY_BYTES: usize = 512 * 1024;
const HANGUP_TWIML: &str =
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Response><Hangup/></Response>";

pub struct VoiceHttpServer {
    listener: HttpListener,
}

pub(crate) struct ServerState {
    pub(crate) cfg: VoiceConfig,
    pub(crate) pending: Arc<PendingCallRegistry>,
    pub(crate) handler: Arc<VoiceHandler>,
    pub(crate) client: Arc<SenseClient>,
    pub(crate) telemetry: Arc<dyn TelemetrySink>,
}

impl VoiceHttpServer {
    pub fn start(
        cfg: VoiceConfig,
        pending: Arc<PendingCallRegistry>,
        handler: Arc<VoiceHandler>,
        client: Arc<SenseClient>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind(&cfg.listen)
            .map_err(|e| std::io::Error::other(format!("bind {}: {e}", cfg.listen)))?;
        Self::start_on(listener, cfg, pending, handler, client, telemetry)
    }

    pub(crate) fn start_on(
        listener: TcpListener,
        cfg: VoiceConfig,
        pending: Arc<PendingCallRegistry>,
        handler: Arc<VoiceHandler>,
        client: Arc<SenseClient>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> std::io::Result<Self> {
        let line = Arc::clone(&handler);
        let state = Arc::new(ServerState {
            cfg,
            pending,
            handler,
            client,
            telemetry,
        });
        let token = state.cfg.twilio_auth_token.clone();
        let listener = HttpListener::start_on(listener, MAX_BODY_BYTES, state)?;
        line.serves(listener.local_addr(), token);
        Ok(Self { listener })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listener.local_addr()
    }

    pub fn stop(self) {
        self.listener.stop();
    }
}

impl HttpService for ServerState {
    fn request(&self, req: HttpRequest) -> HttpResponse {
        route(&req, self)
    }

    fn upgrade(&self, req: HttpRequest, stream: TcpStream, leftover: Vec<u8>) {
        let mut stream = stream;
        if req.path() != "/media-stream" {
            let _ = crate::http::write_response(&mut stream, &not_found());
            finish_refusal(&stream);
            return;
        }
        crate::media_stream::serve(&req, stream, leftover, self);
    }
}

fn not_found() -> HttpResponse {
    HttpResponse::text(404, "not found")
}

fn route(req: &HttpRequest, st: &ServerState) -> HttpResponse {
    let path = req.path();
    if path == "/health" && req.method == "GET" {
        let (status, body) = health(st);
        return HttpResponse::new(status, "application/json", body.to_string().into_bytes());
    }

    // Strictly path-confined + token-authenticated audio artifact route (closes V-17).
    if let Some(rest) = path.strip_prefix("/audio/")
        && req.method == "GET"
    {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() != 2 {
            return not_found();
        }
        let token = req
            .header("Authorization")
            .and_then(|h| h.strip_prefix("Bearer "))
            .map(str::to_string)
            .or_else(|| req.query_param("token"))
            .unwrap_or_default();
        return match handle_audio(
            &st.cfg.audio_root_dir,
            parts[0],
            parts[1],
            &token,
            st.cfg.twilio_auth_token.as_bytes(),
            now_ms(),
            st.cfg.max_audio_bytes,
        ) {
            Ok(served) => HttpResponse::new(200, served.content_type, served.bytes),
            Err(MediaError::Unauthorized) => HttpResponse::text(401, "unauthorized"),
            Err(MediaError::PathTraversal | MediaError::ForbiddenExtension) => {
                HttpResponse::text(403, "forbidden")
            }
            Err(_) => not_found(),
        };
    }

    if req.method != "POST" {
        return not_found();
    }
    let Some(endpoint) = ["/incoming", "/stream-ended", "/call-status"]
        .into_iter()
        .find(|e| *e == path)
    else {
        return not_found();
    };
    let params = parse_form_urlencoded(&req.body);
    let full_url = format!("{}{endpoint}", st.cfg.public_base_url.trim_end_matches('/'));
    if !verify_twilio_signature(
        &st.cfg.twilio_auth_token,
        &full_url,
        &params,
        req.header("X-Twilio-Signature"),
    ) {
        return HttpResponse::text(401, "unauthorized");
    }
    let call_sid = params.get("CallSid").map(String::as_str).unwrap_or("");
    let status = params.get("CallStatus").map(String::as_str).unwrap_or("");
    if endpoint == "/call-status" {
        st.handler.dialer().finished(call_sid, status);
        return xml("<Response/>".into());
    }
    if endpoint == "/incoming" {
        // A signed probe uses a fresh call ID so an older instance also refuses it as unplaced.
        if is_outbound(&params)
            && params
                .get(ROUTE_PROBE_FIELD)
                .is_some_and(|id| id == call_sid)
            && !st.handler.dialer().is_ringing(call_sid)
        {
            let body = json!({"instance": st.handler.instance(), "probe": call_sid});
            return HttpResponse::new(200, "application/json", body.to_string().into_bytes());
        }
        if let Some(greeting) = &st.cfg.greeting {
            st.handler.get_ready(greeting);
        }
        if !st.handler.is_media_live() {
            refuse_call(st, TRANSPORT_PSTN, "no_live_media_actuator");
            return xml(stream_failure_twiml());
        }
        if st.handler.is_stopping() {
            refuse_call(st, TRANSPORT_PSTN, "stopping");
            return xml(stream_failure_twiml());
        }
        // Another app on the account may place calls too; only ours are answered here.
        if is_outbound(&params) && !st.handler.dialer().is_ringing(call_sid) {
            refuse_call(st, TRANSPORT_PSTN, "outbound_call_not_placed_here");
            return xml(HANGUP_TWIML.into());
        }
        st.handler.line_asks(call_sid);
        let nonce = random_token_hex(16);
        return xml(admit_incoming_call(
            &st.cfg,
            &st.pending,
            &params,
            &nonce,
            now_ms(),
        ));
    }
    // `/stream-ended`: Twilio asks what to do once the media stream closes.
    st.handler.line_over(call_sid);
    if status == "failed" || st.handler.caller_external_id(call_sid).is_none() {
        xml(stream_failure_twiml())
    } else {
        xml(HANGUP_TWIML.into())
    }
}

/// The sense's health as `/health` serves it: what it can do right now and why not, from the
/// same capability declaration the host received. 200 only with a live media actuator and a
/// healthy host connection; otherwise 503.
fn health(st: &ServerState) -> (u16, Value) {
    let actuator = st.handler.media_actuator();
    let caps = st.handler.capabilities();
    let (status, detail) = if actuator.is_some() {
        st.client.health()
    } else {
        let (status, detail) = st.handler.down_health();
        (status, Some(detail))
    };
    let ok = actuator.is_some() && matches!(status, HealthStatus::Ready | HealthStatus::Running);
    let body = json!({
        "ok": ok,
        "status": status,
        "detail": detail,
        "media_actuator": actuator,
        "voice_realtime": caps.voice_realtime,
        "actions": caps.actions,
        "instance": st.handler.instance(),
        "active_calls": st.handler.active_calls(),
    });
    (if ok { 200 } else { 503 }, body)
}

fn refuse_call(st: &ServerState, transport: &str, reason: &str) {
    st.telemetry.emit(
        TelemetryEvent::new("sense_voice", "call_refused", Level::Warn, now_ms())
            .attr("transport", transport)
            .attr("reason", reason),
    );
}

fn xml(body: String) -> HttpResponse {
    HttpResponse::new(200, "text/xml; charset=utf-8", body.into_bytes())
}
