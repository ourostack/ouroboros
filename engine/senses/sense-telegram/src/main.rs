//! `sense-telegram`: Telegram Bot API sense binary. Configured by CLI arguments and files only.

use ouro_sense_sdk::keychain::keychain_secret;
use ouro_sense_sdk::telemetry::{TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::{Connector, stdio_connector};
use sense_telegram::{
    DEFAULT_API_ROOT, IngressMode, OutboundConfig, TelegramConfig, TelegramSense,
};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

const USAGE: &str = "usage: sense-telegram (--sense-socket <path> | --stdio) --token-file <path> \\
(--bot-token-file <path> | --bot-token-keychain <service>) \
(--listen <addr:port> --webhook-secret-file <path> | --offset-file <path>) \\
[--sent-file <path>] [--staging-dir <path>] [--api-root <url>]\n  \
--staging-dir is where files people send are kept, under the agent's state/senses; without it, \
staging beside the offset file\n  \
--api-root is https, or http to a proxy on this computer such as http://127.0.0.1:8081";

/// The keychain account the bot token is saved under.
const KEYCHAIN_ACCOUNT: &str = "senses/telegram";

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
    bot_token_file: Option<PathBuf>,
    bot_token_keychain: Option<String>,
    listen: Option<String>,
    webhook_secret_file: Option<PathBuf>,
    offset_file: Option<PathBuf>,
    /// Where how far each message got is kept. Beside the offset file without it.
    sent_file: Option<PathBuf>,
    /// Where files people send are kept. Beside the offset file without it.
    staging_dir: Option<PathBuf>,
    api_root: Option<String>,
}

fn parse(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args::default();
    while let Some(flag) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match flag.as_str() {
            "--sense-socket" => a.socket = Some(val("--sense-socket")?),
            "--stdio" => a.stdio = true,
            "--token-file" => a.token_file = Some(val("--token-file")?.into()),
            "--bot-token-file" => a.bot_token_file = Some(val("--bot-token-file")?.into()),
            "--bot-token-keychain" => a.bot_token_keychain = Some(val("--bot-token-keychain")?),
            "--listen" => a.listen = Some(val("--listen")?),
            "--webhook-secret-file" => {
                a.webhook_secret_file = Some(val("--webhook-secret-file")?.into())
            }
            "--offset-file" => a.offset_file = Some(val("--offset-file")?.into()),
            "--sent-file" => a.sent_file = Some(val("--sent-file")?.into()),
            "--staging-dir" => a.staging_dir = Some(val("--staging-dir")?.into()),
            "--api-root" => a.api_root = Some(val("--api-root")?),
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
    let bot_token = match (&a.bot_token_file, &a.bot_token_keychain) {
        (Some(file), None) => read_secret(file, "bot token")?,
        (None, Some(service)) => keychain_secret(service, KEYCHAIN_ACCOUNT)
            .map_err(|e| format!("the bot token in the keychain: {e}"))?
            .ok_or_else(|| {
                format!("the keychain has no bot token under {service}, {KEYCHAIN_ACCOUNT}")
            })?,
        _ => return Err("choose either --bot-token-file or --bot-token-keychain".into()),
    };
    // With `--offset-file` the record goes beside that; a webhook has only its secret's file.
    // The bot's id, which its token starts with, keeps two bots there apart.
    let sent_file = a.sent_file.or_else(|| {
        let secret = a.webhook_secret_file.as_ref()?;
        let name = secret.file_name()?.to_string_lossy();
        let bot = bot_token.split_once(':').map_or("bot", |(id, _)| id);
        Some(secret.with_file_name(format!("{name}-{bot}-sent.json")))
    });
    let mode = match (a.listen, a.webhook_secret_file, a.offset_file) {
        (Some(listen), Some(sec_file), None) => IngressMode::Webhook {
            listen,
            webhook_secret: read_secret(&sec_file, "webhook secret")?,
        },
        (None, None, Some(offset_file)) => IngressMode::LongPoll {
            offset_file,
            poll_timeout_secs: 20,
        },
        _ => {
            return Err("choose either (--listen + --webhook-secret-file) or --offset-file".into());
        }
    };
    let cfg = TelegramConfig {
        bot_token,
        api_root: a.api_root.unwrap_or_else(|| DEFAULT_API_ROOT.into()),
        mode,
        // Plain http to any other computer is refused.
        allow_loopback_http: true,
        staging_dir: a.staging_dir,
        outbound: OutboundConfig {
            sent_file,
            ..OutboundConfig::default()
        },
    };
    let sense = TelegramSense::start(cfg, &sense_token, connector, Arc::new(StderrSink))
        .map_err(|e| format!("cannot start: {e}"))?;
    sense.wait_for_shutdown();
    sense.stop();
    Ok(())
}

fn main() -> ExitCode {
    if ouro_sense_sdk::sense_version_asked!() {
        return ExitCode::SUCCESS;
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sense-telegram: {e}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
