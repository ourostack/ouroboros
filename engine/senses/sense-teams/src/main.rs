//! `sense-teams`: the Teams sense plugin process. Configured only by arguments and files.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

use ouro_sense_sdk::keychain::keychain_secret;
use ouro_sense_sdk::telemetry::{TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::{Connector, stdio_connector};
use sense_teams::jwt::BOT_FRAMEWORK_OPENID_URL;
use sense_teams::token::{BOT_FRAMEWORK_SCOPE, BOT_FRAMEWORK_TOKEN_URL};
use sense_teams::{
    ClientCredentials, HttpKeySource, TeamsConfig, TeamsSense, resolve_conversations_file,
};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

const USAGE: &str = "usage: sense-teams (--sense-socket <path> | --stdio) --token-file <path> \\
--listen <addr:port> --app-id <id> (--app-secret-file <path> | --app-secret-keychain <service>) \\
--staging-dir <path> \\
[--state-dir <path>] [--conversations-file <path>] [--allowed-tenant <id>]... \\
[--token-url <url>] [--openid-url <url>] [--allow-loopback-http]

Conversation references persist to --conversations-file, else to
<state>/senses/teams/conversations.json under --state-dir or under the bundle state
directory of a daemon-canonical --token-file (<state>/sense-tokens/teams.token) or
--sense-socket (<state>/sense.sock).

--openid-url and --allow-loopback-http let a test stand in for Microsoft on this machine.";
/// The keychain account the bot's secret is saved under.
const ACCOUNT: &str = "senses/teams";

/// Telemetry as JSON lines on stderr (stdout may carry protocol frames in `--stdio` mode).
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
    app_id: Option<String>,
    secret_file: Option<PathBuf>,
    secret_keychain: Option<String>,
    staging_dir: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    conversations_file: Option<PathBuf>,
    tenants: Vec<String>,
    token_url: Option<String>,
    openid_url: Option<String>,
    allow_loopback_http: bool,
}

fn parse(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args::default();
    while let Some(flag) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match flag.as_str() {
            "--sense-socket" => a.socket = Some(value("--sense-socket")?),
            "--stdio" => a.stdio = true,
            "--token-file" => a.token_file = Some(value("--token-file")?.into()),
            "--listen" => a.listen = Some(value("--listen")?),
            "--app-id" => a.app_id = Some(value("--app-id")?),
            "--app-secret-file" => a.secret_file = Some(value("--app-secret-file")?.into()),
            "--app-secret-keychain" => a.secret_keychain = Some(value("--app-secret-keychain")?),
            "--staging-dir" => a.staging_dir = Some(value("--staging-dir")?.into()),
            "--state-dir" => a.state_dir = Some(value("--state-dir")?.into()),
            "--conversations-file" => {
                a.conversations_file = Some(value("--conversations-file")?.into())
            }
            "--allowed-tenant" => a.tenants.push(value("--allowed-tenant")?),
            "--token-url" => a.token_url = Some(value("--token-url")?),
            "--openid-url" => a.openid_url = Some(value("--openid-url")?),
            "--allow-loopback-http" => a.allow_loopback_http = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(a)
}

fn read_secret(path: &PathBuf, what: &str) -> Result<String, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {what} file: {}", e.kind()))?;
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err(format!("{what} file is empty"));
    }
    Ok(text)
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
    let need = |v: &Option<String>, n: &str| v.clone().ok_or_else(|| format!("{n} is required"));
    let app_id = need(&a.app_id, "--app-id")?;
    let listen = need(&a.listen, "--listen")?;
    let token_file = a.token_file.clone().ok_or("--token-file is required")?;
    let staging = a.staging_dir.clone().ok_or("--staging-dir is required")?;
    let sense_token = read_secret(&token_file, "token")?;
    let app_secret = match (&a.secret_file, &a.secret_keychain) {
        (Some(file), None) => read_secret(file, "app secret")?,
        (None, Some(service)) => keychain_secret(service, ACCOUNT)
            .map_err(|e| format!("the app secret in the keychain: {e}"))?
            .ok_or_else(|| format!("the keychain has no app secret under {service}, {ACCOUNT}"))?,
        _ => return Err("give one of --app-secret-file and --app-secret-keychain".into()),
    };
    let token_url = a.token_url.as_deref().unwrap_or(BOT_FRAMEWORK_TOKEN_URL);
    let openid_url = a.openid_url.as_deref().unwrap_or(BOT_FRAMEWORK_OPENID_URL);
    let mut cfg = TeamsConfig::new(&app_id, &listen, staging);
    cfg.allowed_tenants = a.tenants.clone();
    cfg.allow_loopback_http = a.allow_loopback_http;
    cfg.conversations_file = resolve_conversations_file(
        a.conversations_file.as_deref(),
        a.state_dir.as_deref(),
        Some(&token_file),
        a.socket.as_deref().map(Path::new),
    );
    cfg.redact_secrets.push(app_secret.clone());
    let sense = TeamsSense::start(
        cfg,
        &sense_token,
        connector,
        Arc::new(HttpKeySource::new(openid_url)),
        Arc::new(ClientCredentials::with_endpoint(
            &app_id,
            &app_secret,
            token_url,
            BOT_FRAMEWORK_SCOPE,
        )),
        Arc::new(StderrSink),
    )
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
            eprintln!("sense-teams: {e}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
