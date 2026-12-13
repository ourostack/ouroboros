//! `sense-a2a`: Signed Ed25519/X25519 A2A sense binary. Loads identity seeds strictly from OS
//! keychain or agent vault (NEVER from plaintext key files on disk, closing `#1692`).

use ouro_sense_sdk::telemetry::{TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::{Connector, stdio_connector};
use sense_a2a::crypto::A2AIdentity;
use sense_a2a::keystore::{OsKeychainKeyStore, load_or_mint_seed, reject_plaintext_key_path};
use sense_a2a::seen::FileSeenLedger;
use sense_a2a::{
    A2AConfig, A2ASense, DirectSendOptions, load_peers_file, resolve_peers_file, send_direct,
};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

const USAGE: &str = "usage:
  sense-a2a (--sense-socket <path> | --stdio) --token-file <path> \\
    --agent-name <name> --listen <addr:port> --public-url <url> --seen-dir <path> \\
    [--keychain-service <svc>] [--identity-id <id>] [--peers-file <path>] [--state-dir <path>]
  sense-a2a send --to <url> --text <msg> [--agent-name <name>] \\
    [--keychain-service <svc>] [--identity-id <id>] [--to-did <did>] \\
    [--conversation-id <id>] [--ephemeral]

  --peers-file  the agents this one can message: {\"peers\": [{\"did\": \"did:key:...\",
                \"url\": \"https://...\"}]}, with optional relayHandle and relaySendCredential;
                defaults to <state>/senses/a2a/peers.json when that file exists
  --state-dir   the bundle state directory; defaults to the one the token file or socket
                sits in";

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
    agent_name: Option<String>,
    listen: Option<String>,
    public_url: Option<String>,
    seen_dir: Option<PathBuf>,
    keychain_service: Option<String>,
    identity_id: Option<String>,
    peers_file: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    plaintext_key_file: Option<PathBuf>,
}

fn parse(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args::default();
    while let Some(flag) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match flag.as_str() {
            "--sense-socket" => a.socket = Some(val("--sense-socket")?),
            "--stdio" => a.stdio = true,
            "--token-file" => a.token_file = Some(val("--token-file")?.into()),
            "--agent-name" => a.agent_name = Some(val("--agent-name")?),
            "--listen" => a.listen = Some(val("--listen")?),
            "--public-url" => a.public_url = Some(val("--public-url")?),
            "--seen-dir" => a.seen_dir = Some(val("--seen-dir")?.into()),
            "--keychain-service" => a.keychain_service = Some(val("--keychain-service")?),
            "--identity-id" => a.identity_id = Some(val("--identity-id")?),
            "--peers-file" => a.peers_file = Some(val("--peers-file")?.into()),
            "--state-dir" => a.state_dir = Some(val("--state-dir")?.into()),
            "--key-file" | "--plaintext-key-file" | "--client-identity-file" => {
                a.plaintext_key_file = Some(val(&flag)?.into());
            }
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

#[derive(Default)]
struct SendArgs {
    to: Option<String>,
    text: Option<String>,
    agent_name: Option<String>,
    keychain_service: Option<String>,
    identity_id: Option<String>,
    to_did: Option<String>,
    conversation_id: Option<String>,
    ephemeral: bool,
    plaintext_key_file: Option<PathBuf>,
}

fn parse_send(mut it: impl Iterator<Item = String>) -> Result<SendArgs, String> {
    let mut a = SendArgs::default();
    while let Some(flag) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match flag.as_str() {
            "--to" => a.to = Some(val("--to")?),
            "--text" => a.text = Some(val("--text")?),
            "--agent-name" => a.agent_name = Some(val("--agent-name")?),
            "--keychain-service" => a.keychain_service = Some(val("--keychain-service")?),
            "--identity-id" => a.identity_id = Some(val("--identity-id")?),
            "--to-did" => a.to_did = Some(val("--to-did")?),
            "--conversation-id" => a.conversation_id = Some(val("--conversation-id")?),
            "--ephemeral" => a.ephemeral = true,
            "--key-file" | "--plaintext-key-file" | "--client-identity-file" => {
                a.plaintext_key_file = Some(val(&flag)?.into());
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(a)
}

fn run_send(args: Vec<String>) -> Result<(), String> {
    let a = parse_send(args.into_iter())?;
    if let Some(p) = &a.plaintext_key_file {
        reject_plaintext_key_path(p).map_err(|e| e.to_string())?;
    }
    let to_url = a.to.ok_or("--to is required")?;
    let text = a.text.ok_or("--text is required")?;
    let identity = if a.ephemeral {
        A2AIdentity::generate()?
    } else {
        let svc = a.keychain_service.unwrap_or_else(|| "bot.ouro.a2a".into());
        let id_key = a
            .identity_id
            .or_else(|| a.agent_name.clone())
            .unwrap_or_else(|| "default".into());
        let store = OsKeychainKeyStore::new(&svc);
        let seed = load_or_mint_seed(&store, &id_key).map_err(|e| e.to_string())?;
        A2AIdentity::from_seed(seed)
    };
    let mut opts = DirectSendOptions::new(to_url, text);
    opts.agent_name = a.agent_name;
    opts.peer_did = a.to_did;
    opts.conversation_id = a.conversation_id;
    let reply = send_direct(&opts, &identity)?;
    println!("{reply}");
    Ok(())
}

fn run() -> Result<(), String> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.first().map(String::as_str) == Some("send") {
        return run_send(raw.into_iter().skip(1).collect());
    }
    let a = parse(raw.into_iter())?;
    if let Some(p) = &a.plaintext_key_file {
        reject_plaintext_key_path(p).map_err(|e| e.to_string())?;
    }
    let connector = host_connector(&a)?;
    let token_file = a.token_file.ok_or("--token-file is required")?;
    let sense_token = read_secret(&token_file, "token")?;
    let agent_name = a.agent_name.ok_or("--agent-name is required")?;
    let listen = a.listen.ok_or("--listen is required")?;
    let public_url = a.public_url.ok_or("--public-url is required")?;
    let seen_dir = a.seen_dir.ok_or("--seen-dir is required")?;
    let peers_file = resolve_peers_file(
        a.peers_file.as_deref(),
        a.state_dir.as_deref(),
        Some(&token_file),
        a.socket.as_deref().map(Path::new),
    );
    let peers = match &peers_file {
        Some(path) => load_peers_file(path)?,
        None => Default::default(),
    };
    // Every local check runs before the keychain is opened, so a bad flag never reaches it.
    let seen = Arc::new(
        FileSeenLedger::open(&seen_dir, ouro_sense_sdk::now_ms())
            .map_err(|e| format!("cannot open seen ledger: {e}"))?,
    );

    let svc = a.keychain_service.unwrap_or_else(|| "bot.ouro.a2a".into());
    let id_key = a.identity_id.unwrap_or_else(|| agent_name.clone());
    let store = OsKeychainKeyStore::new(&svc);
    let seed = load_or_mint_seed(&store, &id_key).map_err(|e| e.to_string())?;
    let identity = A2AIdentity::from_seed(seed);
    let mut cfg = A2AConfig::new(&agent_name, &listen, &public_url);
    cfg.peers = peers;
    let sense = A2ASense::start(
        cfg,
        &sense_token,
        identity,
        seen,
        None,
        connector,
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
            eprintln!("sense-a2a: {e}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
