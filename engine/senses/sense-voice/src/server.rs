//! HTTP listener for Twilio webhooks, OpenAI Realtime SIP webhooks, and strictly path-confined,
//! token-authenticated `/audio/<call_id>/<file>` serving.

use crate::handler::VoiceHandler;
use crate::sip::{SipWebhookOutcome, handle_sip_incoming, verify_openai_webhook};
use crate::twilio::{
    admit_incoming_call, parse_form_urlencoded, stream_failure_twiml, verify_twilio_signature,
};
use crate::{TRANSPORT_PSTN, TRANSPORT_SIP, VoiceConfig, capabilities, unconfigured_health_detail};
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{HealthStatus, SenseClient, now_ms, random_token_hex};
use ouro_voice_sense::auth::PendingCallRegistry;
use ouro_voice_sense::media::{MediaError, handle_audio};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::io::Read;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tiny_http::{Header, Method, Response, Server, StatusCode};

const MAX_BODY_BYTES: usize = 512 * 1024;
const MAX_SEEN_WEBHOOKS: usize = 8192;

struct SeenWebhooks {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl SeenWebhooks {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            set: HashSet::new(),
        }
    }

    fn insert(&mut self, id: String) -> bool {
        if !self.set.insert(id.clone()) {
            return false;
        }
        self.order.push_back(id);
        while self.order.len() > MAX_SEEN_WEBHOOKS {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }
}

pub struct VoiceHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

struct ServerState {
    cfg: VoiceConfig,
    pending: Arc<PendingCallRegistry>,
    handler: Arc<VoiceHandler>,
    client: Arc<SenseClient>,
    telemetry: Arc<dyn TelemetrySink>,
    seen_webhooks: Mutex<SeenWebhooks>,
}

impl VoiceHttpServer {
    pub fn start(
        cfg: VoiceConfig,
        pending: Arc<PendingCallRegistry>,
        handler: Arc<VoiceHandler>,
        client: Arc<SenseClient>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> std::io::Result<Self> {
        let server = Server::http(&cfg.listen)
            .map_err(|e| std::io::Error::other(format!("bind {}: {e}", cfg.listen)))?;
        let addr = server
            .server_addr()
            .to_ip()
            .ok_or_else(|| std::io::Error::other("listener has no IP address"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let state = Arc::new(ServerState {
            cfg,
            pending,
            handler,
            client,
            telemetry,
            seen_webhooks: Mutex::new(SeenWebhooks::new()),
        });
        let thread = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::SeqCst) {
                match server.recv_timeout(Duration::from_millis(100)) {
                    Ok(Some(req)) => serve_one(req, &state),
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            addr,
            stop,
            thread: Some(thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn serve_one(mut req: tiny_http::Request, st: &ServerState) {
    let url_str = req.url().to_string();
    let path = url_str.split('?').next().unwrap_or("");
    if path == "/health" && *req.method() == Method::Get {
        let (status, body) = health(st);
        respond_json(req, status, &body);
        return;
    }

    // Strictly path-confined + token-authenticated audio artifact route (closes V-17).
    if let Some(rest) = path.strip_prefix("/audio/")
        && *req.method() == Method::Get
    {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() != 2 {
            let _ =
                req.respond(Response::from_string("not found").with_status_code(StatusCode(404)));
            return;
        }
        let token = bearer_header(&req)
            .or_else(|| query_param(&url_str, "token"))
            .unwrap_or_default();
        match handle_audio(
            &st.cfg.audio_root_dir,
            parts[0],
            parts[1],
            &token,
            st.cfg.twilio_auth_token.as_bytes(),
            now_ms(),
            st.cfg.max_audio_bytes,
        ) {
            Ok(served) => {
                let mut resp = Response::from_data(served.bytes).with_status_code(StatusCode(200));
                if let Ok(h) = Header::from_bytes("Content-Type", served.content_type) {
                    resp = resp.with_header(h);
                }
                let _ = req.respond(resp);
            }
            Err(MediaError::Unauthorized) => {
                let _ = req.respond(
                    Response::from_string("unauthorized").with_status_code(StatusCode(401)),
                );
            }
            Err(MediaError::PathTraversal | MediaError::ForbiddenExtension) => {
                let _ = req
                    .respond(Response::from_string("forbidden").with_status_code(StatusCode(403)));
            }
            Err(_) => {
                let _ = req
                    .respond(Response::from_string("not found").with_status_code(StatusCode(404)));
            }
        }
        return;
    }

    if *req.method() != Method::Post {
        let _ = req.respond(Response::from_string("not found").with_status_code(StatusCode(404)));
        return;
    }
    if req.body_length().is_some_and(|n| n > MAX_BODY_BYTES) {
        let _ = req
            .respond(Response::from_string("payload too large").with_status_code(StatusCode(413)));
        return;
    }
    let mut body = Vec::new();
    let limit = (MAX_BODY_BYTES as u64).saturating_add(1);
    if req.as_reader().take(limit).read_to_end(&mut body).is_err() || body.len() > MAX_BODY_BYTES {
        let _ = req
            .respond(Response::from_string("payload too large").with_status_code(StatusCode(413)));
        return;
    }

    match path {
        "/incoming" => {
            let params = parse_form_urlencoded(&body);
            let sig = header_val(&req, "X-Twilio-Signature");
            let full_url = format!("{}/incoming", st.cfg.public_base_url.trim_end_matches('/'));
            if !verify_twilio_signature(
                &st.cfg.twilio_auth_token,
                &full_url,
                &params,
                sig.as_deref(),
            ) {
                let _ = req.respond(
                    Response::from_string("unauthorized").with_status_code(StatusCode(401)),
                );
                return;
            }
            if !st.handler.is_media_live() {
                refuse_call(st, TRANSPORT_PSTN, "no_live_media_actuator");
                respond_xml(req, 200, stream_failure_twiml());
                return;
            }
            let nonce = random_token_hex(16);
            let twiml = admit_incoming_call(&st.cfg, &st.pending, &params, &nonce, now_ms());
            respond_xml(req, 200, twiml);
        }
        "/stream-ended" => {
            let params = parse_form_urlencoded(&body);
            let sig = header_val(&req, "X-Twilio-Signature");
            let full_url = format!(
                "{}/stream-ended",
                st.cfg.public_base_url.trim_end_matches('/')
            );
            if !verify_twilio_signature(
                &st.cfg.twilio_auth_token,
                &full_url,
                &params,
                sig.as_deref(),
            ) {
                let _ = req.respond(
                    Response::from_string("unauthorized").with_status_code(StatusCode(401)),
                );
                return;
            }
            let call_sid = params.get("CallSid").map(String::as_str).unwrap_or("");
            let status = params.get("CallStatus").map(String::as_str).unwrap_or("");
            if status == "failed" || st.handler.caller_external_id(call_sid).is_none() {
                respond_xml(req, 200, stream_failure_twiml());
            } else {
                respond_xml(
                    req,
                    200,
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Response><Hangup/></Response>"
                        .into(),
                );
            }
        }
        "/sip/openai" => {
            let wid = header_val(&req, "webhook-id");
            let wts = header_val(&req, "webhook-timestamp");
            let wsig = header_val(&req, "webhook-signature");
            let now_secs = now_ms() / 1000;
            if !verify_openai_webhook(
                &st.cfg.openai_webhook_secret,
                wid.as_deref(),
                wts.as_deref(),
                wsig.as_deref(),
                &body,
                now_secs,
            ) {
                let _ = req.respond(
                    Response::from_string("unauthorized").with_status_code(StatusCode(401)),
                );
                return;
            }
            if let Some(id) = wid.as_deref() {
                let mut seen = crate::handler::lock(&st.seen_webhooks);
                if !seen.insert(id.into()) {
                    let _ = req.respond(
                        Response::from_string("duplicate").with_status_code(StatusCode(200)),
                    );
                    return;
                }
            }
            let Ok(val) = serde_json::from_slice::<Value>(&body) else {
                let _ = req
                    .respond(Response::from_string("bad json").with_status_code(StatusCode(400)));
                return;
            };
            match handle_sip_incoming(&val, &st.cfg, &st.pending, &st.handler, now_ms()) {
                SipWebhookOutcome::Accepted { .. } | SipWebhookOutcome::Ignored => {
                    let _ =
                        req.respond(Response::from_string("ok").with_status_code(StatusCode(200)));
                }
                SipWebhookOutcome::Rejected(reason) => {
                    st.telemetry.emit(
                        TelemetryEvent::new("sense_voice", "sip_rejected", Level::Warn, now_ms())
                            .attr("reason", reason),
                    );
                    let _ = req
                        .respond(Response::from_string(reason).with_status_code(StatusCode(403)));
                }
                SipWebhookOutcome::Unavailable(reason) => {
                    refuse_call(st, TRANSPORT_SIP, reason);
                    let _ = req
                        .respond(Response::from_string(reason).with_status_code(StatusCode(503)));
                }
            }
        }
        _ => {
            let _ =
                req.respond(Response::from_string("not found").with_status_code(StatusCode(404)));
        }
    }
}

/// The sense's health as `/health` serves it: what it can do right now and why not, from the
/// same capability declaration the host received. 200 only with a live media actuator and a
/// healthy host connection; otherwise 503.
fn health(st: &ServerState) -> (u16, Value) {
    let actuator = st.handler.media_actuator();
    let caps = capabilities(actuator.is_some());
    let (status, detail) = if actuator.is_some() {
        st.client.health()
    } else {
        (
            HealthStatus::NeedsConfig,
            Some(unconfigured_health_detail()),
        )
    };
    let ok = actuator.is_some() && matches!(status, HealthStatus::Ready | HealthStatus::Running);
    let body = json!({
        "ok": ok,
        "status": status,
        "detail": detail,
        "media_actuator": actuator,
        "voice_realtime": caps.voice_realtime,
        "actions": caps.actions,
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

fn respond_json(req: tiny_http::Request, status: u16, body: &Value) {
    let mut resp = Response::from_string(body.to_string()).with_status_code(StatusCode(status));
    if let Ok(h) = Header::from_bytes("Content-Type", "application/json") {
        resp = resp.with_header(h);
    }
    let _ = req.respond(resp);
}

fn respond_xml(req: tiny_http::Request, status: u16, xml: String) {
    let mut resp = Response::from_string(xml).with_status_code(StatusCode(status));
    if let Ok(h) = Header::from_bytes("Content-Type", "text/xml; charset=utf-8") {
        resp = resp.with_header(h);
    }
    let _ = req.respond(resp);
}

fn header_val(req: &tiny_http::Request, name: &str) -> Option<String> {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str().to_string())
}

fn bearer_header(req: &tiny_http::Request) -> Option<String> {
    let h = header_val(req, "Authorization")?;
    h.strip_prefix("Bearer ").map(str::to_string)
}

fn query_param(url_str: &str, key: &str) -> Option<String> {
    let query = url_str.split_once('?')?.1;
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if k == key {
            return Some(v.into_owned());
        }
    }
    None
}
