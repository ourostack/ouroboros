//! `sense-a2a`: the signed Ed25519/X25519 A2A sense, plus `send` (one message to a peer),
//! `join-relay` (reach peers with no direct route) and `identity` (which key an identity signs
//! with, and where that key is kept).
//!
//! Signing keys default to the OS keychain. An operator can make an existing DID independent
//! of the login keychain, in a file encrypted to this machine, with
//! `identity --keep-off-keychain <did>`. An old key file, such as v1's
//! `~/.ouro-cli/a2a/client-identity.json`, is moved into the keychain with
//! `sense-a2a identity --move-key-file <path>` (`#1692`).

use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::{Connector, stdio_connector};
use sense_a2a::crypto::A2AIdentity;
use sense_a2a::handoff::{KeyHandoff, keep_own_handoff, own_handoffs, tell_through_relay};
use sense_a2a::keystore::{
    A2AKeyStore, DEFAULT_IDENTITY_ID, DEFAULT_KEYCHAIN_SERVICE, KeyMove, KeyStoreError,
    OpenedIdentity, OsKeychainKeyStore, canonical_store, choose_store, copy_key_file,
    keep_off_keychain, key_file_did, move_key_file, open_identity, reject_plaintext_key_path,
    v1_client_identity_file, waiting_did,
};
use sense_a2a::seen::FileSeenLedger;
use sense_a2a::vault_key::{KeyVault, open_or_restore};
use sense_a2a::{
    A2AConfig, A2ASense, DirectSendOptions, PeerFiles, RelayClient, board_file_in, bundle_of,
    bundle_state_dir, load_peers_file, lost_own_did, peers_file_in, publish_own_did,
    publish_own_dids, published_own_did, relay_in, resolve_peers_file, send_direct, set_relay,
};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

const USAGE: &str = "usage:
  sense-a2a (--sense-socket <path> | --stdio) --token-file <path> \\
    --agent-name <name> --listen <addr:port> [--public-url <url>] --seen-dir <path> \\
    [--keychain-service <svc>] [--identity-id <id>] [--plaintext-key-dir <dir>] \\
    [--peers-file <path>] [--state-dir <path>]
  sense-a2a send --to <url> --text <msg> [--agent-name <name>] \\
    [--keychain-service <svc>] [--identity-id <id>] [--plaintext-key-dir <dir>] \\
    [--to-did <did>] [--conversation-id <id>] [--ephemeral]
  sense-a2a join-relay <url> --bundle <path> [--identity-id <id>] \\
    [--keychain-service <svc>] [--plaintext-key-dir <dir>]
  sense-a2a leave-relay --bundle <path> [same key options]
  sense-a2a identity [--agent-name <name>] [--identity-id <id>] [--keychain-service <svc>] \\
    [--plaintext-key-dir <dir>] [--move-key-file <path> | --keep-off-keychain <expected-did>] \\
    [--change-key <bundle>] [--copy-key-to <path>] [--expect-did <did>] [--json]

  join-relay    register the agent in this bundle with a relay and name the relay in its peers
                file, so it and its peers on that relay can talk with no direct route. Reads the
                relay's invite from standard input; an agent that is registered already needs none.
                Each agent lists the other's DID in its peers file; a peer reached only through
                the relay has no url there
  leave-relay   take the agent in this bundle off its relay, so peers hear that it is gone
                instead of leaving it messages nobody collects
  --public-url  the address peers reach this agent at; leave it out when only a relay does
  --peers-file  the agents this one can message: {\"peers\": [{\"did\": \"did:key:...\",
                \"url\": \"https://...\"}]}; defaults to <state>/senses/a2a/peers.json when that
                file exists
  --state-dir   the bundle state directory; defaults to the one the token file or socket
                sits in
  --plaintext-key-dir <dir>
                keep signing keys in files only this OS user can read; allowed only on a
                machine with no OS keychain
  --move-key-file <path>
                move the key in a plaintext key file, such as v1's
                ~/.ouro-cli/a2a/client-identity.json, into the key store; the file is left
                holding only where the key went
  --keep-off-keychain <expected-did>
                keep this exact identity in a local file encrypted to this machine and OS user
                instead of the login keychain, so it opens at boot and survives losing the keychain
  --change-key <bundle>
                give the agent in this bundle a new key, for one kept off the keychain. The old
                key signs a handoff that goes out with every later message, so trusted peers
                follow by themselves; restart the agent afterwards
  --copy-key-to <path>
                write the key to a new plaintext file only this OS user can read, to put in a
                vault or bring to another machine; delete the file once it is there
  --expect-did <did>
                with --move-key-file or --copy-key-to, refuse a key that makes another DID;
                give it again for each DID that is right";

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
    plaintext_key_dir: Option<PathBuf>,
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
            "--plaintext-key-dir" => a.plaintext_key_dir = Some(val("--plaintext-key-dir")?.into()),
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

/// The key store for `identity_id`: this machine's OS keychain, or the `--plaintext-key-dir`
/// files where there is no keychain.
fn key_store(
    keychain_service: Option<String>,
    plaintext_key_dir: Option<&Path>,
    identity_id: &str,
) -> Result<Box<dyn A2AKeyStore>, String> {
    if let Some(home) = std::env::home_dir()
        && let Some(store) = canonical_store(&home, identity_id).map_err(|e| e.to_string())?
    {
        if plaintext_key_dir.is_some() {
            return Err(
                "this identity already has a canonical off-keychain file; drop --plaintext-key-dir"
                    .into(),
            );
        }
        return Ok(Box::new(store));
    }
    let service = keychain_service.unwrap_or_else(|| DEFAULT_KEYCHAIN_SERVICE.into());
    choose_store(
        OsKeychainKeyStore::new(&service),
        plaintext_key_dir,
        identity_id,
    )
    .map_err(|e| e.to_string())
}

/// `--identity-id`, else `--agent-name`, else this machine's default client identity.
fn client_identity_id(identity_id: Option<String>, agent_name: Option<&String>) -> String {
    identity_id
        .or_else(|| agent_name.cloned())
        .unwrap_or_else(|| DEFAULT_IDENTITY_ID.into())
}

/// v1's CLI key file, which may still hold the default identity's key.
fn v1_key_file(identity_id: &str) -> Option<PathBuf> {
    if identity_id != DEFAULT_IDENTITY_ID {
        return None;
    }
    std::env::home_dir().map(|home| v1_client_identity_file(&home))
}

/// What the operator should know about the key an identity was opened with.
fn custody_lines(identity_id: &str, opened: &OpenedIdentity) -> Vec<String> {
    let custody = &opened.custody;
    let mut lines = Vec::new();
    if opened.created {
        lines.push(format!(
            "made a new A2A identity `{identity_id}` ({}), kept in {}",
            opened.identity.did,
            custody.describe()
        ));
    }
    if let Some(why) = custody.why.as_deref().filter(|_| custody.plaintext) {
        lines.push(format!(
            "warning: the key for `{identity_id}` is a plaintext file ({}): {why}",
            custody.location
        ));
    }
    lines.extend(opened.notices.iter().map(|n| format!("note: {n}")));
    lines
}

#[derive(Default)]
struct SendArgs {
    to: Option<String>,
    text: Option<String>,
    agent_name: Option<String>,
    keychain_service: Option<String>,
    identity_id: Option<String>,
    plaintext_key_dir: Option<PathBuf>,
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
            "--plaintext-key-dir" => a.plaintext_key_dir = Some(val("--plaintext-key-dir")?.into()),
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
        let id = client_identity_id(a.identity_id, a.agent_name.as_ref());
        let store = key_store(a.keychain_service, a.plaintext_key_dir.as_deref(), &id)?;
        let opened = open_identity(store.as_ref(), &id, v1_key_file(&id).as_deref())
            .map_err(|e| e.to_string())?;
        for line in custody_lines(&id, &opened) {
            eprintln!("sense-a2a: {line}");
        }
        opened.identity
    };
    let mut opts = DirectSendOptions::new(to_url, text);
    opts.agent_name = a.agent_name;
    opts.peer_did = a.to_did;
    opts.conversation_id = a.conversation_id;
    let reply = send_direct(&opts, &identity)?;
    println!("{reply}");
    Ok(())
}

#[derive(Default)]
struct IdentityArgs {
    agent_name: Option<String>,
    identity_id: Option<String>,
    keychain_service: Option<String>,
    plaintext_key_dir: Option<PathBuf>,
    move_key_file: Option<PathBuf>,
    keep_off_keychain: Option<String>,
    copy_key_to: Option<PathBuf>,
    expect_did: Vec<String>,
    change_key: Option<PathBuf>,
    replace_lost_key: Option<PathBuf>,
    json: bool,
    plaintext_key_file: Option<PathBuf>,
}

fn parse_identity(mut it: impl Iterator<Item = String>) -> Result<IdentityArgs, String> {
    let mut a = IdentityArgs::default();
    while let Some(flag) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match flag.as_str() {
            "--agent-name" => a.agent_name = Some(val("--agent-name")?),
            "--identity-id" => a.identity_id = Some(val("--identity-id")?),
            "--keychain-service" => a.keychain_service = Some(val("--keychain-service")?),
            "--plaintext-key-dir" => a.plaintext_key_dir = Some(val("--plaintext-key-dir")?.into()),
            "--move-key-file" => a.move_key_file = Some(val("--move-key-file")?.into()),
            "--change-key" => a.change_key = Some(val("--change-key")?.into()),
            "--replace-lost-key" => {
                a.replace_lost_key = Some(val("--replace-lost-key")?.into());
            }
            "--copy-key-to" => a.copy_key_to = Some(val("--copy-key-to")?.into()),
            "--keep-off-keychain" => a.keep_off_keychain = Some(val("--keep-off-keychain")?),
            "--expect-did" => a.expect_did.push(val("--expect-did")?),
            "--json" => a.json = true,
            "--key-file" | "--plaintext-key-file" | "--client-identity-file" => {
                a.plaintext_key_file = Some(val(&flag)?.into());
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(a)
}

fn run_identity(args: Vec<String>) -> Result<(), String> {
    let a = parse_identity(args.into_iter())?;
    if let Some(p) = &a.plaintext_key_file {
        reject_plaintext_key_path(p).map_err(|e| e.to_string())?;
    }
    let id = client_identity_id(a.identity_id, a.agent_name.as_ref());
    if let Some(bundle) = &a.change_key {
        if a.move_key_file.is_some()
            || a.replace_lost_key.is_some()
            || a.keep_off_keychain.is_some()
            || a.plaintext_key_dir.is_some()
        {
            return Err(
                "--change-key cannot be combined with --replace-lost-key, --move-key-file, --keep-off-keychain or --plaintext-key-dir"
                    .into(),
            );
        }
        let home = std::env::home_dir().ok_or("cannot find the home for the canonical A2A key")?;
        eprintln!("sense-a2a: {}", change_key(&home, &id, bundle)?);
    }
    let store: Box<dyn A2AKeyStore> = if let Some(expected) = &a.keep_off_keychain {
        if a.move_key_file.is_some() || a.plaintext_key_dir.is_some() {
            return Err("--keep-off-keychain cannot be combined with --move-key-file or --plaintext-key-dir".into());
        }
        let home = std::env::home_dir().ok_or("cannot find the home for the canonical A2A key")?;
        let service = a
            .keychain_service
            .as_deref()
            .unwrap_or(DEFAULT_KEYCHAIN_SERVICE);
        Box::new(
            keep_off_keychain(&home, &OsKeychainKeyStore::new(service), &id, expected)
                .map_err(|e| e.to_string())?,
        )
    } else {
        key_store(a.keychain_service, a.plaintext_key_dir.as_deref(), &id)?
    };
    if let Some(bundle) = &a.replace_lost_key {
        eprintln!(
            "sense-a2a: {}",
            replace_lost_key(store.as_ref(), &id, bundle)?
        );
    }
    check_key(
        store.as_ref(),
        &id,
        a.move_key_file.as_deref(),
        a.copy_key_to.is_some(),
        &a.expect_did,
    )?;
    let report = identity_report(
        store.as_ref(),
        &id,
        a.move_key_file.as_deref(),
        v1_key_file(&id).as_deref(),
        a.json,
    )?;
    // Copied after the report, which opens the store and would name any problem with the key.
    if let Some(path) = &a.copy_key_to {
        let did = copy_key_file(store.as_ref(), &id, path).map_err(|e| e.to_string())?;
        eprintln!(
            "sense-a2a: copied the key for {did} to {}. It is plaintext: put it in a vault or on the other machine, then delete it",
            path.display()
        );
    }
    print!("{report}");
    Ok(())
}

#[derive(Default)]
struct JoinArgs {
    relay: Option<String>,
    bundle: Option<PathBuf>,
    identity_id: Option<String>,
    keychain_service: Option<String>,
    plaintext_key_dir: Option<PathBuf>,
}

fn parse_join(mut it: impl Iterator<Item = String>) -> Result<JoinArgs, String> {
    let mut a = JoinArgs::default();
    while let Some(arg) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--bundle" => a.bundle = Some(val("--bundle")?.into()),
            "--identity-id" => a.identity_id = Some(val("--identity-id")?),
            "--keychain-service" => a.keychain_service = Some(val("--keychain-service")?),
            "--plaintext-key-dir" => a.plaintext_key_dir = Some(val("--plaintext-key-dir")?.into()),
            url if !url.starts_with('-') && a.relay.is_none() => a.relay = Some(url.into()),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(a)
}

/// The agent in a bundle, with the key it signs with.
struct BundleAgent {
    me: A2AIdentity,
    /// The name `ouro` knows it by.
    name: String,
    /// The name of its key.
    id: String,
    peers_file: PathBuf,
}

/// Opens the key of the agent in `bundle`, named `id` or after the bundle.
fn bundle_agent(
    bundle: &Path,
    id: Option<String>,
    store: impl FnOnce(&str) -> Result<Box<dyn A2AKeyStore>, String>,
) -> Result<BundleAgent, String> {
    let name = agent_in(bundle);
    let bundle = std::fs::canonicalize(bundle)
        .map_err(|e| format!("cannot open `{}`: {e}", bundle.display()))?;
    let id = id.unwrap_or_else(|| name.clone());
    // A key made here would be one the agent doesn't use.
    let seed = store(&id)?.load_seed(&id).map_err(|e| e.to_string())?;
    let me = seed.map(A2AIdentity::from_seed).ok_or_else(|| {
        format!("no key for `{id}`: name the key this agent uses with --identity-id, or, if it has never talked to other agents, set that up first: ouro connect a2a --agent {name}")
    })?;
    let state = bundle.join("state");
    if let Some(did) = published_own_did(&state).filter(|did| *did != me.did) {
        return Err(format!(
            "the key for `{id}` is {}, but the agent in `{}` uses {did}: name its key with --identity-id",
            me.did,
            bundle.display()
        ));
    }
    Ok(BundleAgent {
        me,
        name,
        id,
        peers_file: peers_file_in(&state),
    })
}

/// The name `ouro` knows the agent in `bundle` by: the path's own, which a link to a folder with
/// another name keeps.
fn agent_in(bundle: &Path) -> String {
    let real = std::fs::canonicalize(bundle).unwrap_or_default();
    let name = bundle.file_name().or(real.file_name());
    let name = name.unwrap_or_default().to_string_lossy();
    name.strip_suffix(".ouro").unwrap_or(&name).to_owned()
}

fn run_join_relay(args: Vec<String>) -> Result<String, String> {
    let a = parse_join(args.into_iter())?;
    let relay = a
        .relay
        .ok_or("name the relay: sense-a2a join-relay <url> --bundle <path>")?;
    let bundle = a.bundle.ok_or("--bundle is required")?;
    let (service, dir) = (a.keychain_service, a.plaintext_key_dir);
    let agent = bundle_agent(&bundle, a.identity_id, |id| {
        key_store(service, dir.as_deref(), id)
    })?;
    eprintln!(
        "sense-a2a: reading the relay's invite from standard input. Paste it and press Return; an agent that is registered there already needs none, so just press Return"
    );
    let mut invite = String::new();
    std::io::stdin()
        .read_line(&mut invite)
        .map_err(|e| format!("cannot read the invite: {e}"))?;
    join_relay(&agent, &relay, invite.trim())
}

/// Registers `agent` with `relay` and names the relay in its peers file. Returns what the
/// operator should know.
fn join_relay(agent: &BundleAgent, relay: &str, invite: &str) -> Result<String, String> {
    let BundleAgent {
        me,
        name,
        id,
        peers_file,
    } = agent;
    let client = RelayClient::new(relay, me)?;
    if peers_file.exists()
        && let Some(old) = relay_in(peers_file)?
        && RelayClient::new(&old, me).is_ok_and(|old| old.url() != client.url())
    {
        let key = if id == name {
            String::new()
        } else {
            format!(" --identity-id {id}")
        };
        return Err(format!(
            "this agent uses the relay at {old}, where peers would go on leaving it messages. Leave it first: ouro a2a relay leave --agent {name}{key}"
        ));
    }
    client
        .register(Some(invite).filter(|i| !i.is_empty()))
        .map_err(|e| {
            let next = match e.status {
                Some(403) if invite.is_empty() => ". It wants an invite, which whoever runs the relay makes. Paste it when asked, or pipe it in",
                Some(403) => ". Get a new invite from whoever runs the relay",
                Some(409) => ": this agent registered there under another address of the same relay. Join with that address",
                _ => "",
            };
            format!("the relay at {} did not register {}: {}{next}", client.url(), me.did, e.why)
        })?;
    set_relay(peers_file, Some(client.url()))?;
    Ok(format!(
        "{} is registered with the relay at {}, named in {}. A peer on the same relay needs this DID in its peers file, and this agent needs the peer's. Then restart the agent: ouro restart --sense a2a --agent {name}",
        me.did,
        client.url(),
        peers_file.display()
    ))
}

fn run_leave_relay(args: Vec<String>) -> Result<String, String> {
    let a = parse_join(args.into_iter())?;
    if a.relay.is_some() {
        return Err("leave-relay takes no URL: it leaves the relay in the peers file".into());
    }
    let bundle = a.bundle.ok_or("--bundle is required")?;
    let (service, dir) = (a.keychain_service, a.plaintext_key_dir);
    leave_relay(&bundle_agent(&bundle, a.identity_id, |id| {
        key_store(service, dir.as_deref(), id)
    })?)
}

fn leave_relay(agent: &BundleAgent) -> Result<String, String> {
    let file = &agent.peers_file;
    let relay = if file.exists() { relay_in(file)? } else { None };
    let relay = relay.ok_or_else(|| format!("`{}` names no relay", file.display()))?;
    leave(&agent.me, &relay, file)?;
    set_relay(file, None)?;
    let next = match load_peers_file(file) {
        Ok(_) => String::new(),
        Err(e) => format!(". Before that, give each peer a `url` or take it out: {e}"),
    };
    Ok(format!(
        "{} is off the relay at {relay}. Restart the agent: ouro restart --sense a2a --agent {}{next}",
        agent.me.did, agent.name
    ))
}

/// Takes `me` off `relay`, given the peers in `file`.
fn leave(me: &A2AIdentity, relay: &str, file: &Path) -> Result<(), String> {
    let client = RelayClient::new(relay, me)?;
    let peers = client.sender_digests(load_peers_file(file)?.keys());
    client.leave(&peers).map_err(|e| {
        format!(
            "{} is still on the relay at {relay}: {e}. If that relay is gone for good, delete `relay` from {}",
            me.did,
            file.display()
        )
    })
}

/// Gives the agent in `bundle` a new key, keeping the handoff that leads its peers to it. Returns
/// what the operator should know.
fn change_key(home: &Path, id: &str, bundle: &Path) -> Result<String, String> {
    let store = canonical_store(home, id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| {
            format!(
                "the key for `{id}` is not kept off the keychain, so it was not changed. Move it first with: ouro a2a identity --agent {} --identity-id {id} --keep-off-keychain",
                agent_in(bundle)
            )
        })?;
    let state = bundle.join("state");
    let (old, new) = store
        .change_key(id, |old, new| {
            // The handoff has to go to the agent that uses this key.
            match published_own_did(&state) {
                Some(did) if did == old.did => {}
                found => {
                    return Err(format!(
                        "the key was not changed: `{}` publishes {} and this key is {}. Name the bundle of the agent that uses it",
                        bundle.display(),
                        found.as_deref().unwrap_or("no DID"),
                        old.did
                    ));
                }
            }
            // The relay keeps taking messages for the old key, which nothing would open.
            let peers_file = peers_file_in(&state);
            if let Ok(Some(relay)) = relay_in(&peers_file) {
                leave(old, &relay, &peers_file)
                    .map_err(|e| format!("the key was not changed: {e}"))?;
            }
            keep_own_handoff(bundle, old, new, ouro_sense_sdk::now_ms())
        })
        .map_err(|e| e.to_string())?;
    let mut lines = vec![format!(
        "changed the key for `{id}` from {} to {}. The running agent signs with the old key until you restart it: ouro restart --sense a2a --agent {}",
        old.did,
        new.did,
        agent_in(bundle)
    )];
    if let Err(e) = publish_own_did(&state, &new.did) {
        lines.push(format!(
            "the bundle still publishes the old DID ({e}); the restart publishes the new one"
        ));
    }
    lines.push(
        "the restart also saves the new key in the agent's vault, for an agent that has one. Any other copy you made is of the old key and no longer restores this agent".into(),
    );
    lines.extend(tell_peers_on_relay(id, bundle, &old, &new));
    // What a buddy sealed to the old key opens with nothing now.
    lines.push(format!(
        "if a buddy agent keeps vault copies with this one, seal them again: ouro vault escrow --agent <buddy>, then ouro vault escrow --agent {id}"
    ));
    Ok(lines.join("\nsense-a2a: "))
}

/// Tells the peers on the agent's relay of its `new` key, when it uses one. Returns what the
/// operator should know.
fn tell_peers_on_relay(
    id: &str,
    bundle: &Path,
    old: &A2AIdentity,
    new: &A2AIdentity,
) -> Vec<String> {
    let mut lines = Vec::new();
    let peers_file = peers_file_in(&bundle.join("state"));
    if let Ok(Some(relay)) = relay_in(&peers_file) {
        lines.push(format!(
            "peers on the relay at {relay} move to the new key within seconds. They and the agent don't hear each other until you register the new key with a new invite and restart the agent: ouro a2a relay join {relay} --agent {} --identity-id {id}",
            agent_in(bundle)
        ));
        // The key has changed whatever happens here, so a failure is said and not returned.
        let untold = load_peers_file(&peers_file).and_then(|peers| {
            tell_through_relay(&relay, old, new, &own_handoffs(bundle)?, peers.keys())
        });
        for (peer, why) in untold.unwrap_or_else(|why| vec![("the peers on it".into(), why)]) {
            lines.push(format!(
                "{peer} couldn't be told of the new key through the relay: {why}. If it has a `url`, the agent tells it there after the restart. If not, it doesn't hear this agent until {} is in its peers file and friend record",
                new.did
            ));
        }
    }
    lines
}

/// Gives the agent in `bundle` a new key in place of one that is gone, and keeps the lost DID in
/// the bundle: [`sign_for_new_key`] leads its peers on from there once the vault opens. Until then
/// a buddy can seal the agent's vault unlock to the new key. Returns what to do next.
fn replace_lost_key(store: &dyn A2AKeyStore, id: &str, bundle: &Path) -> Result<String, String> {
    let state = bundle.join("state");
    let published = published_own_did(&state).ok_or_else(|| {
        format!(
            "`{}` publishes no DID, so no key was lost: the agent makes its first one when it starts",
            bundle.display()
        )
    })?;
    // A wrong `id` has no key either, which says nothing about the agent's own.
    let own = agent_in(bundle);
    if id != own
        && let Ok(Some(seed)) = store.load_seed(&own)
        && A2AIdentity::from_seed(seed).did == published
    {
        return Err(format!(
            "the key is not lost: this machine has {published}, under the name `{own}`. Nothing was changed"
        ));
    }
    // An address lost before this one is the one peers know, unless it led them on to this one.
    let lost = match lost_own_did(&state) {
        Some(first) if !has_handoff(bundle, &first, &published)? => first,
        _ => published.clone(),
    };
    let cannot =
        |e: std::io::Error| format!("cannot write the bundle's a2a/public-identity.json: {e}");
    // Kept before there is a new key, so stopping halfway never forgets it.
    let keep_lost = || publish_own_dids(&state, &published, Some(&lost)).map_err(cannot);
    let new = match store.load_seed(id) {
        Ok(Some(seed)) => {
            return Err(format!(
                "the key for `{id}` is not lost: this machine has {}. To change it, use --change-key",
                A2AIdentity::from_seed(seed).did
            ));
        }
        Ok(None) => {
            keep_lost()?;
            let opened = open_identity(store, id, v1_key_file(id).as_deref());
            opened.map_err(|e| e.to_string())?.identity
        }
        // A sealed key from another machine, or a damaged one, which this store never replaces.
        Err(KeyStoreError::KeptKeyLost { path, .. }) => {
            keep_lost()?;
            let aside = format!("{path}.lost-{}", ouro_sense_sdk::now_ms());
            if let Err(e) = std::fs::rename(&path, &aside)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(format!("cannot move `{path}` aside: {e}"));
            }
            let new = A2AIdentity::generate()?;
            store
                .put_back(id, new.ed25519_seed())
                .map_err(|e| e.to_string())?;
            new
        }
        Err(e) => return Err(e.to_string()),
    };
    publish_own_dids(&state, &new.did, Some(&lost)).map_err(cannot)?;
    Ok(format!(
        "{lost} is lost, and the agent is now {}. Its peers refuse the new key until the old one, in the agent's vault, signs for it; the agent does that when it starts and its vault opens. If the vault doesn't open here, a buddy that keeps its unlock seals it to the new key: ouro vault escrow --agent <buddy>, then here: ouro vault unlock --agent {id} --from-escrow <buddy>",
        new.did
    ))
}

fn has_handoff(bundle: &Path, old: &str, new: &str) -> Result<bool, String> {
    let leads = |h: &KeyHandoff| h.old_did == old && h.new_did == new;
    Ok(own_handoffs(bundle)?.iter().any(leads))
}

/// Has the lost key, from the vault, sign the handoff to the agent's `new` one, so its peers follow
/// it as they follow a key changed on purpose. Returns what the operator should know, or why it
/// has to be tried again.
fn sign_for_new_key(
    bundle: &Path,
    vault: Option<&KeyVault>,
    new: &A2AIdentity,
) -> Result<Option<String>, String> {
    let state = bundle.join("state");
    let Some(lost) = lost_own_did(&state) else {
        return Ok(None);
    };
    let settled = || publish_own_dids(&state, &new.did, None).map_err(|e| e.to_string());
    if lost == new.did {
        // It came back before a new one was made.
        return settled().map(|_| None);
    }
    if has_handoff(bundle, &lost, &new.did)? {
        return Ok(None);
    }
    let Some(vault) = vault else {
        return Ok(Some(format!(
            "peers still know this agent as {lost}, and it has no vault here to get that key from. Until it does, link each peer to {} by hand",
            new.did
        )));
    };
    let old = vault.read(&lost).map_err(|why| {
        format!(
            "peers still know this agent as {lost}, and its old key can't be read from the vault to lead them to {}: {why}",
            new.did
        )
    })?;
    let Some(old) = old.map(A2AIdentity::from_seed) else {
        settled()?;
        return Ok(Some(format!(
            "the agent's vault has no key for {lost}, so nothing can lead its peers to {}: re-link each of them",
            new.did
        )));
    };
    keep_own_handoff(bundle, &old, new, ouro_sense_sdk::now_ms())?;
    Ok(Some(format!(
        "the lost key for {lost} came back from the vault and signed for {}, so peers follow",
        new.did
    )))
}

/// Tells the peers on the relay of the key that took a lost one's place, and forgets the lost DID.
/// Peers with a `url` hear it from the running sense. An error is worth another try later.
fn tell_after_loss(
    id: &str,
    bundle: &Path,
    vault: &KeyVault,
    new: &A2AIdentity,
) -> Result<Vec<String>, String> {
    let state = bundle.join("state");
    let Some(lost) = lost_own_did(&state) else {
        return Ok(Vec::new());
    };
    let mut lines = Vec::new();
    let peers_file = peers_file_in(&state);
    if peers_file.exists()
        && let Some(relay) = relay_in(&peers_file)?
    {
        let old = vault.read(&lost)?;
        let old = A2AIdentity::from_seed(old.ok_or("the vault no longer has the lost key")?);
        // A relay that turns the old key away has answered; a silent one is asked again.
        if let Err(e) = RelayClient::new(&relay, &old)?.waiting()
            && e.status != Some(401)
        {
            return Err(format!(
                "peers on the relay at {relay} aren't told of the new key yet: {}",
                e.why
            ));
        }
        lines = tell_peers_on_relay(id, bundle, &old, new);
        // Told first: messages already waiting for the old key keep it there, and nothing opens
        // those.
        if let Err(e) = leave(&old, &relay, &peers_file) {
            lines.push(format!(
                "the lost key is still on the relay at {relay}: {e}"
            ));
        }
    }
    publish_own_dids(&state, &new.did, None).map_err(|e| e.to_string())?;
    Ok(lines)
}

/// Refuses to copy a key that isn't there, and to move or copy one that makes another DID than
/// `expected`. Has to run before [`identity_report`], which makes a key when there is none.
fn check_key(
    store: &dyn A2AKeyStore,
    id: &str,
    move_from: Option<&Path>,
    copies: bool,
    expected: &[String],
) -> Result<(), String> {
    let check = |given: Option<String>| match given {
        Some(given) if !expected.is_empty() && !expected.contains(&given) => Err(format!(
            "that key is for {given}, and this agent is known as {}. Nothing was changed",
            expected.join(" or ")
        )),
        _ => Ok(()),
    };
    if let Some(path) = move_from {
        return check(key_file_did(path).map_err(|e| e.to_string())?);
    }
    if !copies {
        return Ok(());
    }
    // Loading takes a waiting key file in and empties it, so that one is checked first.
    check(waiting_did(store, id).map_err(|e| e.to_string())?)?;
    let seed = store.load_seed(id).map_err(|e| e.to_string())?;
    let seed = seed.ok_or_else(|| {
        format!("there is no key for `{id}` here, so nothing was copied and no key was made")
    })?;
    check(Some(A2AIdentity::from_seed(seed).did))
}

/// What `sense-a2a identity` prints: the identity's DID and where its key is kept, after moving
/// the key in `move_from` into `store` when one is given. Makes a key when the identity has
/// none, as `send` and the sense would.
fn identity_report(
    store: &dyn A2AKeyStore,
    id: &str,
    move_from: Option<&Path>,
    legacy_key_file: Option<&Path>,
    as_json: bool,
) -> Result<String, String> {
    let moved = match move_from {
        Some(path) => Some((
            path,
            move_key_file(path, store, id).map_err(|e| e.to_string())?,
        )),
        None => None,
    };
    let opened = open_identity(store, id, legacy_key_file).map_err(|e| e.to_string())?;
    if as_json {
        let moved = moved.map(|(path, outcome)| {
            json!({
                "from": path.display().to_string(),
                "outcome": match outcome {
                    KeyMove::Moved { .. } => "moved",
                    KeyMove::AlreadyStored { .. } => "alreadyStored",
                },
            })
        });
        let out = json!({
            "identityId": id,
            "did": opened.identity.did,
            "created": opened.created,
            "custody": opened.custody,
            "move": moved,
            "notices": opened.notices,
        });
        return Ok(format!("{out}\n"));
    }
    let mut lines = Vec::new();
    if let Some((path, outcome)) = moved {
        let path = path.display();
        lines.push(match outcome {
            KeyMove::Moved { .. } => format!(
                "moved the key in {path} into the key store; the file now holds only where it went"
            ),
            KeyMove::AlreadyStored { .. } => format!(
                "the key in {path} was already in the key store; the file now holds only where it is"
            ),
        });
    }
    lines.push(format!("identity:    {id}"));
    lines.push(format!("did:         {}", opened.identity.did));
    lines.push(format!("kept in:     {}", opened.custody.describe()));
    lines.push(format!("readable by: {}", opened.custody.readable_by));
    lines.extend(custody_lines(id, &opened));
    Ok(lines.join("\n") + "\n")
}

/// Records where the sense's key is kept: a warning when it is a plaintext file.
fn report_custody(sink: &dyn TelemetrySink, identity_id: &str, opened: &OpenedIdentity) {
    let custody = &opened.custody;
    let level = if custody.plaintext {
        Level::Warn
    } else {
        Level::Info
    };
    let mut event = TelemetryEvent::new(
        "sense_a2a",
        "identity_custody",
        level,
        ouro_sense_sdk::now_ms(),
    )
    .attr("identity_id", identity_id)
    .attr("did", opened.identity.did.as_str())
    .attr("store", custody.store)
    .attr("location", custody.location.as_str())
    .attr("plaintext", custody.plaintext)
    .attr("readable_by", custody.readable_by)
    .attr("created", opened.created)
    .attr("notices", opened.notices.clone());
    if let Some(why) = &custody.why {
        event = event.attr("why", why.as_str());
    }
    sink.emit(event);
}

fn run() -> Result<(), String> {
    let mut raw: Vec<String> = std::env::args().skip(1).collect();
    match raw.first().map(String::as_str) {
        Some("send") => return run_send(raw.split_off(1)),
        Some("identity") => return run_identity(raw.split_off(1)),
        _ => {}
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
    let seen_dir = a.seen_dir.ok_or("--seen-dir is required")?;
    let peers_file = resolve_peers_file(
        a.peers_file.as_deref(),
        a.state_dir.as_deref(),
        Some(&token_file),
        a.socket.as_deref().map(Path::new),
    );
    let (relay, peers) = match &peers_file {
        Some(path) => (relay_in(path)?, load_peers_file(path)?),
        None => Default::default(),
    };
    if a.public_url.is_none() && relay.is_none() {
        return Err("--public-url is required for an agent that uses no relay".into());
    }
    // Every local check runs before the keychain is opened, so a bad flag never reaches it.
    let seen = Arc::new(
        FileSeenLedger::open(&seen_dir, ouro_sense_sdk::now_ms())
            .map_err(|e| format!("cannot open seen ledger: {e}"))?,
    );

    let id_key = a.identity_id.unwrap_or_else(|| agent_name.clone());
    let store = key_store(a.keychain_service, a.plaintext_key_dir.as_deref(), &id_key)?;
    let state_dir = a
        .state_dir
        .as_deref()
        .map(Path::to_path_buf)
        .or_else(|| bundle_state_dir(Some(&token_file), a.socket.as_deref().map(Path::new)));
    let bundle = state_dir.as_deref().and_then(bundle_of);
    let vault = bundle.as_deref().and_then(KeyVault::of);
    // The daemon restarts a sense that doesn't connect, unless it says it is waiting.
    let say_waiting = || {
        if let Some(bundle) = &bundle
            && let Err(e) = ouro_sense_sdk::waiting::waiting(bundle, sense_a2a::SENSE_ID)
        {
            eprintln!("sense-a2a: could not say it is waiting: {e}");
        }
    };
    let opened = loop {
        say_waiting();
        match open_or_restore(
            store.as_ref(),
            &id_key,
            v1_key_file(&id_key).as_deref(),
            state_dir.as_deref().and_then(published_own_did).as_deref(),
            vault.as_ref(),
        ) {
            Ok(opened) => break opened,
            // It waits here rather than exit, because launchd would start it again in 5 s and
            // each start opens the vault. A minute (this lane, 2026-12-23, a guess) is soon
            // enough after someone unlocks the vault or puts the key back by hand.
            Err(e @ KeyStoreError::NotInVault { .. }) => {
                eprintln!("sense-a2a: {e}. Trying again in a minute");
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    let telemetry: Arc<dyn TelemetrySink> = Arc::new(StderrSink);
    report_custody(telemetry.as_ref(), &id_key, &opened);
    if let Some(dir) = &state_dir
        && let Err(e) = publish_own_did(dir, &opened.identity.did)
    {
        eprintln!("sense-a2a: could not publish this agent's DID into its bundle: {e}");
    }
    if let Some(bundle) = &bundle {
        let said = loop {
            say_waiting();
            match sign_for_new_key(bundle, vault.as_ref(), &opened.identity) {
                Ok(said) => break said,
                // No peer accepts the new key before this, so it waits, as for a lost key above.
                Err(e) => {
                    eprintln!("sense-a2a: {e}. Trying again in a minute");
                    std::thread::sleep(std::time::Duration::from_secs(60));
                }
            }
        };
        if let Some(said) = said {
            eprintln!("sense-a2a: {said}");
        }
        if let Some(vault) = vault.clone() {
            let (id, bundle, new) = (id_key.clone(), bundle.clone(), opened.identity.clone());
            // In the background: answering messages doesn't wait for the relay.
            std::thread::spawn(move || {
                let mut said = String::new();
                loop {
                    match tell_after_loss(&id, &bundle, &vault, &new) {
                        Ok(lines) => {
                            for line in lines {
                                eprintln!("sense-a2a: {line}");
                            }
                            return;
                        }
                        Err(e) if e != said => {
                            eprintln!("sense-a2a: {e}. Trying again each minute");
                            said = e;
                        }
                        Err(_) => {}
                    }
                    std::thread::sleep(std::time::Duration::from_secs(60));
                }
            });
        }
    }
    // Every start, so a changed key gets its copy without anyone remembering to make one. In the
    // background: answering messages doesn't wait for the vault.
    if let Some(vault) = vault {
        let telemetry = telemetry.clone();
        let did = opened.identity.did.clone();
        std::thread::spawn(move || {
            let saved = vault.save(store.as_ref(), &id_key);
            let level = if saved.is_ok() {
                Level::Info
            } else {
                Level::Warn
            };
            let mut event = TelemetryEvent::new(
                "sense_a2a",
                "identity_vault_copy",
                level,
                ouro_sense_sdk::now_ms(),
            )
            .attr("did", did)
            .attr("in_vault", saved.is_ok());
            if let Err(why) = saved {
                event = event.attr("why", why);
            }
            telemetry.emit(event);
        });
    }
    let mut cfg = A2AConfig::new(&agent_name, &listen, "");
    cfg.staging_dir = state_dir.as_ref().map(|dir| dir.join("senses/a2a-staging"));
    cfg.outbound_receipts_file = state_dir
        .as_ref()
        .map(|dir| dir.join("senses/a2a/outbound-receipts.json"));
    cfg.public_url = a.public_url;
    cfg.peers = peers;
    // Named even before it exists: `ouro a2a onboard` may write it while this runs.
    let peers_file = peers_file.or_else(|| state_dir.as_deref().map(peers_file_in));
    cfg.peers_file = peers_file.clone();
    cfg.board_file = peers_file.as_deref().map(board_file_in);
    if let Some(bundle) = &bundle {
        cfg.agent_file = Some(bundle.join("agent.json"));
        cfg.own_handoffs = own_handoffs(bundle).unwrap_or_else(|e| {
            eprintln!("sense-a2a: peers that missed a key change may refuse this agent: {e}");
            Vec::new()
        });
    }
    cfg.peer_files = bundle.map(|bundle| PeerFiles { bundle, peers_file });
    let relay = match relay {
        Some(url) => Some(Arc::new(RelayClient::new(&url, &opened.identity)?)),
        None => None,
    };
    let sense = A2ASense::start(
        cfg,
        &sense_token,
        opened.identity,
        seen,
        relay,
        connector,
        telemetry,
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
    let mut raw: Vec<String> = std::env::args().skip(1).collect();
    let on_a_relay = match raw.first().map(String::as_str) {
        Some("join-relay") => Some(run_join_relay(raw.split_off(1))),
        Some("leave-relay") => Some(run_leave_relay(raw.split_off(1))),
        _ => None,
    };
    if let Some(done) = on_a_relay {
        // Without the usage text: each of its errors says what to do.
        return match done {
            Ok(said) => {
                println!("{said}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("sense-a2a: {e}");
                ExitCode::from(2)
            }
        };
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sense-a2a: {e}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use sense_a2a::keystore::{KeyCustody, MemoryKeyStore};
    use serde_json::Value;
    use std::sync::Mutex;

    fn args(list: &[&str]) -> impl Iterator<Item = String> {
        list.iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn every_command_takes_the_key_store_flags() {
        let run = parse(args(&[
            "--plaintext-key-dir",
            "/keys",
            "--identity-id",
            "a",
        ]))
        .unwrap();
        assert_eq!(run.plaintext_key_dir, Some(PathBuf::from("/keys")));
        let send = parse_send(args(&["--plaintext-key-dir", "/keys"])).unwrap();
        assert_eq!(send.plaintext_key_dir, Some(PathBuf::from("/keys")));
        let identity = parse_identity(args(&[
            "--plaintext-key-dir",
            "/keys",
            "--move-key-file",
            "/old.json",
            "--keychain-service",
            "svc",
            "--agent-name",
            "slugger",
            "--json",
        ]))
        .unwrap();
        assert_eq!(identity.plaintext_key_dir, Some(PathBuf::from("/keys")));
        assert_eq!(identity.move_key_file, Some(PathBuf::from("/old.json")));
        assert_eq!(identity.keychain_service.as_deref(), Some("svc"));
        assert!(identity.json);
        assert_eq!(
            parse_identity(args(&["--move-key-file"])).err().as_deref(),
            Some("--move-key-file needs a value")
        );
        assert_eq!(
            parse_identity(args(&["--bogus"])).err().as_deref(),
            Some("unknown argument --bogus")
        );
        let expecting = parse_identity(args(&["--expect-did", "did:key:z1"])).unwrap();
        assert_eq!(expecting.expect_did, ["did:key:z1"]);
        let named = parse_identity(args(&["--client-identity-file", "/k.json"])).unwrap();
        assert_eq!(named.plaintext_key_file, Some(PathBuf::from("/k.json")));
    }

    #[test]
    fn joining_a_relay_registers_the_agents_own_key_and_keeps_its_peers() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("ada.ouro");
        let state = bundle.join("state");
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let asked = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen = Arc::clone(&asked);
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
                let known = body["inviteToken"] == "good";
                seen.lock().unwrap().push(body);
                let (status, said) = if known {
                    (200, r#"{"handle":"x"}"#)
                } else {
                    (403, r#"{"error":"invite_invalid"}"#)
                };
                let _ =
                    req.respond(tiny_http::Response::from_string(said).with_status_code(status));
            }
        });
        std::fs::create_dir_all(&state).unwrap();
        let seeded = Mutex::new(false);
        let agent = || {
            bundle_agent(&bundle, None, |id| {
                let store = MemoryKeyStore::new();
                if *seeded.lock().unwrap() {
                    store.store_seed(id, &[7; 32]).unwrap();
                }
                Ok(Box::new(store))
            })
        };
        let join = |invite: &str| join_relay(&agent()?, &url, invite);
        assert!(join("good").unwrap_err().contains("no key for `ada`"));
        *seeded.lock().unwrap() = true;
        let did = A2AIdentity::from_seed([7; 32].into()).did;
        publish_own_did(&state, "did:key:zSomeoneElse").unwrap();
        assert!(join("good").unwrap_err().contains("did:key:zSomeoneElse"));
        publish_own_did(&state, &did).unwrap();
        assert!(asked.lock().unwrap().is_empty(), "nothing was registered");

        let file = peers_file_in(&state);
        let why = join("stale").unwrap_err();
        assert!(why.contains("invite_invalid. Get a new invite"), "{why}");
        assert!(!file.exists(), "a failed join leaves the agent as it was");

        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let peer = A2AIdentity::from_seed([8; 32].into()).did;
        let peers = json!([{"did": peer, "url": "https://bob.example/a2a"}]);
        std::fs::write(&file, peers.to_string()).unwrap();
        assert!(join("good").unwrap().contains(&did));
        assert_eq!(relay_in(&file).unwrap(), Some(url.clone()));
        assert!(load_peers_file(&file).unwrap().contains_key(&peer));
        let asked = asked.lock().unwrap();
        assert_eq!(asked[1]["handle"], did.as_str());
        assert_eq!(asked[1]["agentCard"], json!({}), "the relay learns no name");
        let elsewhere = join_relay(&agent().unwrap(), "https://other.example", "good");
        assert!(elsewhere.unwrap_err().contains("Leave it first"));
    }

    #[cfg(unix)]
    #[test]
    fn an_agent_is_called_what_its_path_says() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("ada-data");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("ada.ouro");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(agent_in(&link), "ada");
        assert_eq!(
            agent_in(&real.join("../ada-data/..").join("ada-data")),
            "ada-data"
        );
        let here = std::env::current_dir().unwrap();
        assert_eq!(agent_in(Path::new(".")), agent_in(&here));
    }

    #[cfg(unix)]
    #[test]
    fn a_key_that_is_missing_or_another_agents_is_refused_before_anything_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryKeyStore::new();
        let err = check_key(&store, "ada", None, true, &[]).unwrap_err();
        assert!(err.contains("nothing was copied"), "{err}");
        assert!(store.load_seed("ada").unwrap().is_none());

        let other = MemoryKeyStore::new();
        other.store_seed("bo", &[7; 32]).unwrap();
        let file = dir.path().join("bo.json");
        let bo = copy_key_file(&other, "bo", &file).unwrap();
        let before = std::fs::read(&file).unwrap();
        let ada = ["did:key:zAda".to_owned()];
        let err = check_key(&store, "ada", Some(&file), false, &ada).unwrap_err();
        assert!(err.contains(&bo) && err.contains("did:key:zAda"), "{err}");
        assert!(store.load_seed("ada").unwrap().is_none());
        assert_eq!(std::fs::read(&file).unwrap(), before);

        let both = [ada[0].clone(), bo.clone()];
        check_key(&store, "ada", Some(&file), false, &both).unwrap();
        check_key(&store, "ada", Some(&file), false, &[]).unwrap();
        check_key(&other, "bo", None, true, &both).unwrap();
        check_key(&other, "bo", None, true, &ada).unwrap_err();
        check_key(&store, "ada", None, false, &ada).unwrap();

        // A file waiting in the store's own folder is left there too.
        let keys = sense_a2a::keystore::FileKeyStore::new(dir.path(), "test");
        check_key(&keys, "bo", None, true, &ada).unwrap_err();
        assert_eq!(std::fs::read(&file).unwrap(), before);
    }

    #[cfg(unix)]
    #[test]
    fn changing_a_key_keeps_the_handoff_and_only_in_the_bundle_that_uses_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let (home, bundle) = (dir.path().join("home"), dir.path().join("bundle"));
        let state = bundle.join("state");
        let err = change_key(&home, "slugger", &bundle).unwrap_err();
        assert!(err.contains("--keep-off-keychain"), "{err}");

        let login = MemoryKeyStore::new();
        login.store_seed("slugger", &[7; 32]).unwrap();
        let old = open_identity(&login, "slugger", None).unwrap().identity.did;
        let store = keep_off_keychain(&home, &login, "slugger", &old).unwrap();
        let did = || open_identity(&store, "slugger", None).unwrap().identity.did;

        // No published DID, or another agent's: nothing changes.
        assert!(change_key(&home, "slugger", &bundle).is_err());
        publish_own_did(&state, "did:key:zSomeoneElse").unwrap();
        let err = change_key(&home, "slugger", &bundle).unwrap_err();
        assert!(err.contains("did:key:zSomeoneElse"), "{err}");
        assert_eq!(did(), old);
        assert!(own_handoffs(&bundle).unwrap().is_empty());

        publish_own_did(&state, &old).unwrap();
        let said = change_key(&home, "slugger", &bundle).unwrap();
        let new = did();
        assert_ne!(new, old);
        assert!(
            said.contains(&old)
                && said.contains(&new)
                && said.contains("ouro restart --sense a2a --agent bundle")
        );
        assert!(said.contains("ouro vault escrow --agent slugger"), "{said}");
        assert_eq!(published_own_did(&state).as_deref(), Some(new.as_str()));
        let kept = own_handoffs(&bundle).unwrap();
        assert_eq!((&kept[0].old_did, &kept[0].new_did), (&old, &new));
    }

    #[cfg(unix)]
    #[test]
    fn changing_a_key_tells_the_peers_through_the_relay_and_names_those_it_could_not() {
        let dir = tempfile::tempdir().unwrap();
        let (home, bundle) = (dir.path().join("home"), dir.path().join("bundle"));
        let state = bundle.join("state");
        let login = MemoryKeyStore::new();
        login.store_seed("ada", &[7; 32]).unwrap();
        let old = A2AIdentity::from_seed([7; 32].into()).did;
        keep_off_keychain(&home, &login, "ada", &old).unwrap();
        publish_own_did(&state, &old).unwrap();
        let [there, away, direct] = [1, 2, 3].map(|n| A2AIdentity::from_seed([n; 32].into()).did);

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let registered = format!("/a2a/{there}");
        let told = Arc::new(Mutex::new(0));
        let count = Arc::clone(&told);
        std::thread::spawn(move || {
            for req in server.incoming_requests() {
                let (status, said) = match req.url() {
                    to if to == registered => {
                        *count.lock().unwrap() += 1;
                        (202, r#"{"taskId":"q1"}"#)
                    }
                    to if to.starts_with("/a2a/") => (404, r#"{"error":"unknown_handle"}"#),
                    _ => (200, r#"{"messages":[]}"#),
                };
                let _ =
                    req.respond(tiny_http::Response::from_string(said).with_status_code(status));
            }
        });
        let file = peers_file_in(&state);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let peers = json!({"relay": url, "peers": [{"did": there}, {"did": away},
            {"did": direct, "url": "https://bob.example/a2a"}]});
        std::fs::write(&file, peers.to_string()).unwrap();

        let said = change_key(&home, "ada", &bundle).unwrap();
        assert_eq!(*told.lock().unwrap(), 1);
        for did in [away, direct] {
            assert!(said.contains(&format!("{did} couldn't be told")), "{said}");
        }
        assert!(said.contains("isn't registered there"), "{said}");
        assert!(!said.contains(&there), "{said}");
    }

    #[test]
    fn an_unnamed_identity_is_this_machines_client_identity_and_only_it_checks_v1s_file() {
        assert_eq!(client_identity_id(None, None), DEFAULT_IDENTITY_ID);
        let agent = "slugger".to_string();
        assert_eq!(client_identity_id(None, Some(&agent)), "slugger");
        assert_eq!(client_identity_id(Some("x".into()), Some(&agent)), "x");
        assert_eq!(v1_key_file("slugger"), None);
        if let Some(path) = v1_key_file(DEFAULT_IDENTITY_ID) {
            assert!(path.ends_with(".ouro-cli/a2a/client-identity.json"));
        }
    }

    #[test]
    fn the_identity_report_makes_a_key_once_and_says_where_it_is() {
        let store = MemoryKeyStore::new();
        let first = identity_report(&store, "alice", None, None, false).unwrap();
        assert!(first.contains("identity:    alice\n"), "{first}");
        assert!(first.contains("kept in:     memory (this process, identity alice)"));
        assert!(first.contains("made a new A2A identity `alice`"), "{first}");
        let again = identity_report(&store, "alice", None, None, false).unwrap();
        assert!(!again.contains("made a new"), "{again}");

        let json: Value =
            serde_json::from_str(&identity_report(&store, "alice", None, None, true).unwrap())
                .unwrap();
        assert_eq!(json["identityId"], "alice");
        assert_eq!(json["created"], false);
        assert_eq!(json["custody"]["store"], "memory");
        assert_eq!(json["custody"]["plaintext"], false);
        assert!(json["move"].is_null());
        assert_eq!(json["notices"], serde_json::json!([]));
        assert!(first.contains(json["did"].as_str().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn the_identity_report_moves_a_key_file_in_and_says_so() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, identity: &A2AIdentity| {
            let path = dir.path().join(name);
            let body = serde_json::json!({
                "version": 1,
                "did": identity.did,
                "seed": URL_SAFE_NO_PAD.encode(identity.ed25519_seed()),
            });
            std::fs::write(&path, body.to_string()).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            path
        };
        let old = A2AIdentity::generate().unwrap();
        let first = write("first.json", &old);
        let store = MemoryKeyStore::new();
        let report = identity_report(&store, "default", Some(&first), Some(&first), false).unwrap();
        assert!(report.starts_with(&format!("moved the key in {}", first.display())));
        assert!(
            report.contains(&format!("did:         {}\n", old.did)),
            "{report}"
        );
        assert!(!report.contains("made a new"), "{report}");

        let copy = write("copy.json", &old);
        let json: Value = serde_json::from_str(
            &identity_report(&store, "default", Some(&copy), None, true).unwrap(),
        )
        .unwrap();
        assert_eq!(json["move"]["outcome"], "alreadyStored");
        assert_eq!(json["move"]["from"], copy.display().to_string());
        assert_eq!(json["did"], old.did);

        // A file that cannot be moved stops the report before anything is shown or made.
        let err = identity_report(&store, "other", Some(&copy), None, false).unwrap_err();
        assert!(err.contains("already moved"), "{err}");
        assert!(store.load_seed("other").unwrap().is_none());
    }

    fn opened(plaintext: bool, notices: Vec<String>) -> OpenedIdentity {
        OpenedIdentity {
            identity: A2AIdentity::generate().unwrap(),
            custody: KeyCustody {
                store: if plaintext {
                    "plaintext-file"
                } else {
                    "macos-keychain"
                },
                location: "/keys/alice.json".into(),
                plaintext,
                readable_by: "test readers",
                why: plaintext.then(|| "this test machine has no keychain".to_string()),
            },
            created: false,
            notices,
        }
    }

    #[test]
    fn a_plaintext_key_is_flagged_and_notices_are_passed_on() {
        let plain = opened(true, vec!["an old file is still there".into()]);
        assert_eq!(
            custody_lines("alice", &plain),
            [
                "warning: the key for `alice` is a plaintext file (/keys/alice.json): this test machine has no keychain",
                "note: an old file is still there",
            ]
        );
        assert!(custody_lines("alice", &opened(false, Vec::new())).is_empty());
    }

    #[derive(Default)]
    struct Recorded(Mutex<Vec<TelemetryEvent>>);

    impl TelemetrySink for Recorded {
        fn emit(&self, event: TelemetryEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    #[test]
    fn the_sense_reports_its_key_custody_and_warns_only_for_a_plaintext_key() {
        let sink = Recorded::default();
        let plain = opened(true, vec!["note".into()]);
        report_custody(&sink, "alice", &plain);
        report_custody(&sink, "alice", &opened(false, Vec::new()));
        let events = sink.0.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].name, "identity_custody");
        assert_eq!(events[0].level, Level::Warn);
        assert_eq!(events[0].attrs["plaintext"], true);
        assert_eq!(events[0].attrs["store"], "plaintext-file");
        assert_eq!(events[0].attrs["did"], plain.identity.did);
        assert_eq!(events[0].attrs["why"], "this test machine has no keychain");
        assert_eq!(events[0].attrs["notices"], serde_json::json!(["note"]));
        assert_eq!(events[1].level, Level::Info);
        assert!(!events[1].attrs.contains_key("why"));
        let seed = URL_SAFE_NO_PAD.encode(plain.identity.ed25519_seed());
        let line = serde_json::to_string(&events[0]).unwrap();
        assert!(!line.contains(&seed));
    }
}
