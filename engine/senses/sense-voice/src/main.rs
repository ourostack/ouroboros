//! `sense-voice`: phone calls over Twilio Media Streams with a Realtime model, on OpenAI or
//! Azure OpenAI, as the call's ears and a speech model as its voice. Configured by CLI arguments and files only (zero
//! environment variables).
//!
//! With a Twilio account SID, auth token and OpenAI API key that check out, it runs the live
//! media plane. With any of them missing or refused, it still runs, reports `needs_config`
//! naming exactly which, and refuses calls. While Twilio or the model's service cannot be reached
//! at startup it reports `error`; once that changes it exits non-zero so its supervisor starts it
//! again.

use ouro_sense_sdk::keychain::keychain_secret;
use ouro_sense_sdk::now_ms;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::{Connector, stdio_connector};
use sense_voice::bridge::{BridgeConfig, CredentialProblem, TwilioRealtimeBridge};
use sense_voice::opening::greeting;
use sense_voice::{CallControlSink, UnconfiguredCallControl, VoiceConfig, VoiceSense};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

const USAGE: &str = "usage: sense-voice (--sense-socket <path> | --stdio) --token-file <path> \\
--agent-id <id> --listen <addr:port> --public-base-url <url> \\
(--keychain <service> | --twilio-auth-token-file <path> [--openai-api-key-file <path>]) \\
--audio-root-dir <path> [--twilio-account-sid <AC...>] \\
[--voice <name>] [--realtime-model <model>] [--transcription-model <model>] \\
[--speech-model <model>] [--azure-endpoint <url>] [--talks]

  --keychain  read the Twilio auth token and the OpenAI API key from this service in the login
              keychain, where `ouro-v2 senses --connect voice` saves them
  --speech-model  have this text-to-speech model read the replies, such as gpt-4o-mini-tts.
              Without it the Realtime model does, and it can answer a question it was given to ask
  --azure-endpoint  use this Azure OpenAI resource, such as https://<name>.openai.azure.com,
              instead of OpenAI: the API key is that resource's, and --realtime-model,
              --transcription-model and --speech-model name its deployments. With
              https://<name>.services.ai.azure.com, Azure runs --realtime-model and
              --transcription-model itself, such as gpt-realtime-2.1 and mai-transcribe-2
  --talks     on a call the agent makes, let the Realtime model hold the conversation from what the
              agent told it, and ask the agent for the rest. Give it a model good enough for that,
              such as gpt-realtime-2.1; without this, the agent writes every reply";

/// Where the keychain holds each secret. `ouro-v2 senses --connect voice` saves them under the
/// same names.
const TWILIO_ACCOUNT: &str = "senses/voice-twilio";
const OPENAI_ACCOUNT: &str = "senses/voice-openai";
/// How long after finding a service out of reach the sense tries it again.
const TRY_AGAIN: Duration = Duration::from_secs(5);

/// Measured on Azure's `gpt-realtime-mini`: https://github.com/ourostack/ouroboros/issues/3862.
const NO_SPEECH_MODEL: &str = "the Realtime model reads the replies, and it can answer a question it was given to ask, with made-up facts; deploy gpt-4o-mini-tts and name the deployment in --speech-model";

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
    keychain: Option<String>,
    twilio_auth_token_file: Option<PathBuf>,
    audio_root_dir: Option<PathBuf>,
    twilio_account_sid: Option<String>,
    openai_api_key_file: Option<PathBuf>,
    voice: Option<String>,
    realtime_model: Option<String>,
    transcription_model: Option<String>,
    speech_model: Option<String>,
    azure_endpoint: Option<String>,
    talks: bool,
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
            "--keychain" => a.keychain = Some(val("--keychain")?),
            "--twilio-auth-token-file" => {
                a.twilio_auth_token_file = Some(val("--twilio-auth-token-file")?.into())
            }
            "--audio-root-dir" => a.audio_root_dir = Some(val("--audio-root-dir")?.into()),
            "--twilio-account-sid" => a.twilio_account_sid = Some(val("--twilio-account-sid")?),
            "--openai-api-key-file" => {
                a.openai_api_key_file = Some(val("--openai-api-key-file")?.into())
            }
            "--voice" => a.voice = Some(val("--voice")?),
            "--realtime-model" => a.realtime_model = Some(val("--realtime-model")?),
            "--transcription-model" => a.transcription_model = Some(val("--transcription-model")?),
            "--speech-model" => a.speech_model = Some(val("--speech-model")?),
            "--azure-endpoint" => a.azure_endpoint = Some(val("--azure-endpoint")?),
            "--talks" => a.talks = true,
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

fn saved_secret(service: &str, account: &str, what: &str) -> Result<String, String> {
    keychain_secret(service, account)
        .map_err(|e| format!("the {what} in the keychain: {e}"))?
        .ok_or_else(|| format!("the keychain has no {what} under {service}, {account}"))
}

fn twilio_auth_token(a: &Args) -> Result<String, String> {
    match (&a.keychain, &a.twilio_auth_token_file) {
        (Some(service), None) => saved_secret(service, TWILIO_ACCOUNT, "Twilio auth token"),
        (None, Some(file)) => read_secret(file, "twilio auth token"),
        _ => Err("give either --keychain or --twilio-auth-token-file".into()),
    }
}

fn openai_api_key(a: &Args) -> Result<String, String> {
    match (&a.keychain, &a.openai_api_key_file) {
        (Some(service), None) => saved_secret(service, OPENAI_ACCOUNT, "OpenAI API key"),
        (None, Some(file)) => read_secret(file, "OpenAI API key"),
        (Some(_), Some(_)) => Err("give either --keychain or --openai-api-key-file".into()),
        (None, None) => Err("missing the OpenAI API key: pass --openai-api-key-file".into()),
    }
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

/// The media plane, or why there is none. `Err` only when a service could not be reached.
fn media_plane(
    a: &Args,
    twilio_auth_token: &str,
    telemetry: &Arc<dyn TelemetrySink>,
) -> Result<Arc<dyn CallControlSink>, String> {
    let Some(sid) = a
        .twilio_account_sid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(unconfigured(
            "missing the Twilio account SID: pass --twilio-account-sid",
        ));
    };
    let key = match openai_api_key(a) {
        Ok(k) => k,
        Err(e) => return Ok(unconfigured(e)),
    };
    let mut cfg = BridgeConfig::new(sid, twilio_auth_token, &key);
    if let Some(v) = &a.voice {
        cfg.voice = v.clone();
    }
    if let Some(m) = &a.realtime_model {
        cfg.realtime_model = m.clone();
    }
    if let Some(m) = &a.transcription_model {
        cfg.transcription_model = m.clone();
    }
    cfg.speech_model = a.speech_model.clone();
    cfg.talks = a.talks;
    if let Some(endpoint) = &a.azure_endpoint {
        cfg.on_azure(endpoint);
    }
    match sense_voice::bridge::verify_credentials(&cfg) {
        Ok(()) => {
            if cfg.azure && cfg.speech_model.is_none() {
                telemetry.emit(
                    TelemetryEvent::new("sense_voice", "no_speech_model", Level::Warn, now_ms())
                        .attr("detail", NO_SPEECH_MODEL),
                );
            }
            Ok(Arc::new(TwilioRealtimeBridge::new(
                cfg,
                Arc::clone(telemetry),
            )))
        }
        Err(CredentialProblem::Rejected(reason)) => Ok(unconfigured(reason)),
        Err(CredentialProblem::Unreachable(reason)) => Err(reason),
    }
}

fn unconfigured(reason: impl Into<String>) -> Arc<dyn CallControlSink> {
    Arc::new(UnconfiguredCallControl::because(reason))
}

fn run() -> Result<(), String> {
    let a = parse(std::env::args().skip(1))?;
    let connector = host_connector(&a)?;
    let sense_token = read_secret(
        a.token_file.as_ref().ok_or("--token-file is required")?,
        "token",
    )?;
    let agent_id = a.agent_id.clone().ok_or("--agent-id is required")?;
    let listen = a.listen.clone().ok_or("--listen is required")?;
    let public_base_url = a
        .public_base_url
        .clone()
        .ok_or("--public-base-url is required")?;
    let twilio_auth_token = twilio_auth_token(&a)?;
    let audio_root_dir = a
        .audio_root_dir
        .clone()
        .ok_or("--audio-root-dir is required")?;
    let telemetry: Arc<dyn TelemetrySink> = Arc::new(StderrSink);
    let plane = media_plane(&a, &twilio_auth_token, &telemetry);
    let outage = plane.as_ref().err().cloned();
    let control = plane.unwrap_or_else(|why| Arc::new(UnconfiguredCallControl::unreachable(why)));

    let mut cfg = VoiceConfig::new(
        &agent_id,
        &listen,
        &public_base_url,
        &twilio_auth_token,
        audio_root_dir,
    );
    cfg.greeting = Some(greeting(&agent_id));
    #[cfg(unix)]
    let mut ending = signal_hook::iterator::Signals::new([signal_hook::consts::SIGTERM])
        .map_err(|e| format!("cannot start: {e}"))?;
    let sense = VoiceSense::start(
        cfg,
        &sense_token,
        connector,
        control,
        Arc::clone(&telemetry),
    )
    .map_err(|e| format!("cannot start: {e}"))?;
    // An update or a restart ends the sense with SIGTERM. Callers get a word before it goes.
    #[cfg(unix)]
    {
        let shutdown = sense.shutdown_signal();
        std::thread::spawn(move || {
            if ending.forever().next().is_some() {
                shutdown.trigger();
            }
        });
    }
    // What the host may ask of a sense is settled as it connects, so a new answer needs a new start.
    let mut over = false;
    while !over && !sense.shut_down(TRY_AGAIN) {
        over = outage.is_some() && media_plane(&a, &twilio_auth_token, &telemetry).err() != outage;
    }
    sense.stop();
    match outage.filter(|_| over) {
        Some(was) => Err(format!("starting again, as this has changed: {was}")),
        None => Ok(()),
    }
}

fn main() -> ExitCode {
    if ouro_sense_sdk::sense_version_asked!() {
        return ExitCode::SUCCESS;
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sense-voice: {e}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
