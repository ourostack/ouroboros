//! `sense-mail`: Mail sense binary. Zero embedded SMTP listener; configured by CLI arguments
//! and files only (zero environment variables).

use ouro_sense_sdk::telemetry::{TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::{Connector, stdio_connector};
use sense_mail::{
    HeyAdapter, MailAdapter, MailCompartmentKind, MailPlacement, MailSense, MailSenseConfig,
    ResolvedMailAddress, WorkSubstrateAdapter, WorkSubstrateConfig, reject_embedded_smtp,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

const USAGE: &str = "usage: sense-mail (--sense-socket <path> | --stdio) --token-file <path> \\
--agent-id <id> --mailbox <addr> (--work-substrate-url <url> --api-token-file <path> | --hey-bin <path>) \\
[--private-key-id <id> --private-key-file <path>] [--poll-secs <n>]";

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
    mailbox: Option<String>,
    work_substrate_url: Option<String>,
    api_token_file: Option<PathBuf>,
    hey_bin: Option<String>,
    private_key_id: Option<String>,
    private_key_file: Option<PathBuf>,
    poll_secs: Option<u64>,
    smtp_requested: bool,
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
            "--mailbox" => a.mailbox = Some(val("--mailbox")?),
            "--work-substrate-url" => a.work_substrate_url = Some(val("--work-substrate-url")?),
            "--api-token-file" => a.api_token_file = Some(val("--api-token-file")?.into()),
            "--hey-bin" => a.hey_bin = Some(val("--hey-bin")?),
            "--private-key-id" => a.private_key_id = Some(val("--private-key-id")?),
            "--private-key-file" => a.private_key_file = Some(val("--private-key-file")?.into()),
            "--poll-secs" => {
                let s = val("--poll-secs")?;
                a.poll_secs = Some(s.parse::<u64>().map_err(|_| "bad --poll-secs")?);
            }
            "--enable-smtp" | "--smtp-port" | "--smtp-host" => {
                a.smtp_requested = true;
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(a)
}

fn read_file(path: &PathBuf, what: &str) -> Result<String, String> {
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
    reject_embedded_smtp(a.smtp_requested).map_err(|e| e.to_string())?;
    let connector = host_connector(&a)?;
    let sense_token = read_file(&a.token_file.ok_or("--token-file is required")?, "token")?;
    let agent_id = a.agent_id.ok_or("--agent-id is required")?;
    let mailbox = a.mailbox.ok_or("--mailbox is required")?;

    let mut private_keys = BTreeMap::new();
    if let (Some(kid), Some(kf)) = (a.private_key_id, a.private_key_file) {
        private_keys.insert(kid, read_file(&kf, "private key")?);
    }

    let adapter: Arc<dyn MailAdapter> = if let Some(url) = a.work_substrate_url {
        let api_token = read_file(
            &a.api_token_file.ok_or("--api-token-file is required")?,
            "api token",
        )?;
        Arc::new(WorkSubstrateAdapter::new(WorkSubstrateConfig {
            base_url: url,
            bearer_token: api_token,
            agent_id: agent_id.clone(),
            allow_loopback_http: false,
            timeout: Duration::from_secs(15),
        })?)
    } else if let Some(hey_bin) = a.hey_bin {
        Arc::new(HeyAdapter::new(&hey_bin, &mailbox))
    } else {
        return Err("configure --work-substrate-url or --hey-bin".into());
    };

    let cfg = MailSenseConfig {
        resolved_mailbox: ResolvedMailAddress {
            address: mailbox.clone(),
            agent_id,
            mailbox_id: mailbox,
            compartment_kind: MailCompartmentKind::Native,
            compartment_id: "native".into(),
            key_id: private_keys.keys().next().cloned().unwrap_or_default(),
            public_key_pem: String::new(),
            default_placement: MailPlacement::Screener,
            source: None,
        },
        sender_policies: vec![],
        private_keys,
        autonomy_policy: None,
        poll_interval: Duration::from_secs(a.poll_secs.unwrap_or(30)),
        embedded_smtp_enabled: false,
    };

    let sense = MailSense::start(cfg, &sense_token, connector, adapter, Arc::new(StderrSink))
        .map_err(|e| e.to_string())?;
    sense.wait_for_shutdown();
    sense.stop();
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sense-mail: {e}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
