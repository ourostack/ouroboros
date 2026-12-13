//! `sense-voice`: Twilio Media Streams / OpenAI Realtime SIP sense binary. Configured by CLI
//! arguments and files only (zero environment variables).
//!
//! No live media bridge ships in this binary yet, so it runs with `UnconfiguredCallControl`:
//! it reports `needs_config`, refuses incoming calls, and answers speech and call control with
//! an explicit `unavailable` error rather than a receipt for something that never happened.

use ouro_sense_sdk::telemetry::{TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::{Connector, stdio_connector};
use sense_voice::{UnconfiguredCallControl, VoiceConfig, VoiceSense};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

const USAGE: &str = "usage: sense-voice (--sense-socket <path> | --stdio) --token-file <path> \\
--agent-id <id> --listen <addr:port> --public-base-url <url> --twilio-auth-token-file <path> \\
--openai-webhook-secret-file <path> --audio-root-dir <path> [--sip-uri <uri>]";

struct StderrSink;

impl TelemetrySink for StderrSink {
    fn emit(&self, event: TelemetryEvent) {
        if let Ok(line) = serde_json::to_string(&event) {
            eprintln!("{line}");
        }
    }
}

#[derive(Default)]
struct Args {
    socket: Option<String>,
    stdio: bool,
    token_file: Option<PathBuf>,
    agent_id: Option<String>,
    listen: Option<String>,
    public_base_url: Option<String>,
    twilio_auth_token_file: Option<PathBuf>,
    openai_webhook_secret_file: Option<PathBuf>,
    audio_root_dir: Option<PathBuf>,
    sip_uri: Option<String>,
}

fn parse(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args::default();
    while let Some(flag) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match flag.as_str() {
            "--sense-socket" => a.socket = Some(val("--sense-socket")?),
            "--stdio" => a.stdio = true,
            "--token-file" => a.token_file = Some(val("--token-file")?.into()),
            "--agent-id" => a.agent_id = Some(val("--agent-id")?),
            "--listen" => a.listen = Some(val("--listen")?),
            "--public-base-url" => a.public_base_url = Some(val("--public-base-url")?),
            "--twilio-auth-token-file" => {
                a.twilio_auth_token_file = Some(val("--twilio-auth-token-file")?.into())
            }
            "--openai-webhook-secret-file" => {
                a.openai_webhook_secret_file = Some(val("--openai-webhook-secret-file")?.into())
            }
            "--audio-root-dir" => a.audio_root_dir = Some(val("--audio-root-dir")?.into()),
            "--sip-uri" => a.sip_uri = Some(val("--sip-uri")?),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(a)
}

fn read_secret(path: &PathBuf, what: &str) -> Result<String, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {what} file: {}", e.kind()))?;
    let trimmed = text.trim().to_string();
    if trimmed.is_empty() {
        return Err(format!("{what} file is empty"));
    }
    Ok(trimmed)
}

fn host_connector(a: &Args) -> Result<Arc<dyn Connector>, String> {
    match (&a.socket, a.stdio) {
        (Some(_), true) => Err("use either --sense-socket or --stdio, not both".into()),
        (None, false) => Err("one of --sense-socket or --stdio is required".into()),
        (None, true) => Ok(Arc::new(stdio_connector())),
        #[cfg(unix)]
        (Some(path), false) => Ok(Arc::new(ouro_sense_sdk::transport::unix_connector(
            path.into(),
        ))),
        #[cfg(windows)]
        (Some(name), false) => Ok(Arc::new(ouro_sense_sdk::transport::pipe_connector(
            name.clone(),
        ))),
    }
}

fn run() -> Result<(), String> {
    let a = parse(std::env::args().skip(1))?;
    let connector = host_connector(&a)?;
    let sense_token = read_secret(&a.token_file.ok_or("--token-file is required")?, "token")?;
    let agent_id = a.agent_id.ok_or("--agent-id is required")?;
    let listen = a.listen.ok_or("--listen is required")?;
    let public_base_url = a.public_base_url.ok_or("--public-base-url is required")?;
    let twilio_auth_token = read_secret(
        &a.twilio_auth_token_file
            .ok_or("--twilio-auth-token-file is required")?,
        "twilio auth token",
    )?;
    let openai_webhook_secret = read_secret(
        &a.openai_webhook_secret_file
            .ok_or("--openai-webhook-secret-file is required")?,
        "openai webhook secret",
    )?;
    let audio_root_dir = a.audio_root_dir.ok_or("--audio-root-dir is required")?;

    let mut cfg = VoiceConfig::new(
        &agent_id,
        &listen,
        &public_base_url,
        &twilio_auth_token,
        &openai_webhook_secret,
        audio_root_dir,
    );
    cfg.sip_uri = a.sip_uri;
    let sense = VoiceSense::start(
        cfg,
        &sense_token,
        connector,
        Arc::new(UnconfiguredCallControl),
        Arc::new(StderrSink),
    )
    .map_err(|e| format!("cannot start: {e}"))?;
    sense.wait_for_shutdown();
    sense.stop();
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sense-voice: {e}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
