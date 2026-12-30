//! `sense-imessage`: BlueBubbles iMessage sense binary. Configured by CLI arguments and files only.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

use ouro_sense_sdk::keychain::keychain_secret;
use ouro_sense_sdk::telemetry::{TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::{Connector, stdio_connector};
use sense_imessage::{IMessageConfig, IMessageSense};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

const USAGE: &str = "usage: sense-imessage (--sense-socket <path> | --stdio) --token-file <path> \\
--listen <addr:port> --server-url <url> --staging-dir <path> [--allow-loopback-http] \\
(--password-file <path> --webhook-secret-file <path> | --keychain <service>)";
/// The keychain accounts BlueBubbles' password and the webhook secret are saved under.
const PASSWORD_ACCOUNT: &str = "senses/imessage";
const WEBHOOK_ACCOUNT: &str = "senses/imessage-webhook";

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
    listen: Option<String>,
    server_url: Option<String>,
    password_file: Option<PathBuf>,
    webhook_secret_file: Option<PathBuf>,
    keychain: Option<String>,
    staging_dir: Option<PathBuf>,
    allow_loopback_http: bool,
}

fn parse(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args::default();
    while let Some(flag) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match flag.as_str() {
            "--sense-socket" => a.socket = Some(val("--sense-socket")?),
            "--stdio" => a.stdio = true,
            "--token-file" => a.token_file = Some(val("--token-file")?.into()),
            "--listen" => a.listen = Some(val("--listen")?),
            "--server-url" => a.server_url = Some(val("--server-url")?),
            "--password-file" => a.password_file = Some(val("--password-file")?.into()),
            "--webhook-secret-file" => {
                a.webhook_secret_file = Some(val("--webhook-secret-file")?.into())
            }
            "--keychain" => a.keychain = Some(val("--keychain")?),
            "--staging-dir" => a.staging_dir = Some(val("--staging-dir")?.into()),
            "--allow-loopback-http" => a.allow_loopback_http = true,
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
    let listen = a.listen.ok_or("--listen is required")?;
    let server_url = a.server_url.ok_or("--server-url is required")?;
    let token = read_secret(&a.token_file.ok_or("--token-file is required")?, "token")?;
    let (password, webhook_secret) = match (&a.password_file, &a.webhook_secret_file, &a.keychain) {
        (Some(password), Some(webhook), None) => (
            read_secret(password, "password")?,
            read_secret(webhook, "webhook secret")?,
        ),
        (None, None, Some(service)) => (
            saved_secret(service, PASSWORD_ACCOUNT, "password")?,
            saved_secret(service, WEBHOOK_ACCOUNT, "webhook secret")?,
        ),
        _ => {
            return Err(
                "give either --password-file and --webhook-secret-file, or --keychain".into(),
            );
        }
    };
    let staging = a.staging_dir.ok_or("--staging-dir is required")?;
    let mut cfg = IMessageConfig::new(&listen, &server_url, &password, &webhook_secret, staging);
    cfg.allow_loopback_http =
        a.allow_loopback_http || sense_imessage::is_loopback_http_url(&server_url);
    let sense = IMessageSense::start(cfg, &token, connector, Arc::new(StderrSink))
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
            eprintln!("sense-imessage: {e}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
