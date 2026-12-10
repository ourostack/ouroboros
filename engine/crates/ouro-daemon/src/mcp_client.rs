//! Runtime MCP client wiring `agent.json`'s `mcpServers` entries into the daemon toolset.
//!
//! Features:
//! - JSON-RPC 2.0 over stdio (`initialize` -> `notifications/initialized` -> `tools/list` ->
//!   `tools/call`) via `ouro_mcp::StdioTransport` + `ouro_mcp::Client` (plus HTTP support when an
//!   entry declares `url`).
//! - Lazy, parallel, resilient startup: spawn errors, missing required vault references, and
//!   handshake timeouts record non-blocking diagnostics (`mcp_diagnostics`) and never crash boot.
//! - Resolves `vault:<item>/<field>` (required) and `vault?:<item>/<field>` (optional, omitted if
//!   missing) env/header values via [`CredentialManager`], registering every resolved secret with
//!   [`SecretRedactor`].
//! - Namespaces discovered tools as `mcp__<server>__<tool>` with `Trust::Friend` minimum policy
//!   gating, `SecretRedactor` output scrubbing, and clean child-process teardown on `Drop`.

use crate::ENGINE_VERSION;
use crate::credentials::CredentialManager;
use ouro_core::redact::SecretRedactor;
use ouro_core::{Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust};
use ouro_mcp::{
    Client, ClientOptions, DefaultHandler, HttpTransport, HttpTransportOptions, StdioTransport,
    Tool, Transport,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_MCP_OUTPUT_BYTES: usize = 512 * 1024;
const MAX_TOOL_NAME: usize = 64;

fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let vars = ["USERPROFILE", "HOME"];
    #[cfg(not(windows))]
    let vars = ["HOME", "USERPROFILE"];
    vars.iter().find_map(|key| {
        std::env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    })
}

fn resolve_stdio_cwd(
    bundle_root: &Path,
    cwd: Option<&Path>,
    home: Option<&Path>,
) -> Result<PathBuf, String> {
    let Some(path) = cwd else {
        return Ok(bundle_root.to_path_buf());
    };
    if let Some(raw) = path.to_str()
        && raw.trim_start().starts_with('~')
    {
        let expanded = ouro_mind::expand_tilde(raw, home).ok_or_else(|| {
            format!("cannot expand `cwd` `{raw}` (expected `~/...`, relative, or absolute path)")
        })?;
        return if expanded.is_absolute() {
            Ok(expanded)
        } else {
            Ok(bundle_root.join(expanded))
        };
    }
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(bundle_root.join(path))
    }
}

fn sanitize_ident(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Namespaces an MCP tool as `mcp__<server>__<tool>`, sanitized to `[A-Za-z0-9_-]` and capped
/// at 64 characters with a deterministic SHA-256 suffix on truncation.
pub fn exposed_name(server: &str, tool: &str) -> String {
    let full = format!("mcp__{}__{}", sanitize_ident(server), sanitize_ident(tool));
    if full.len() <= MAX_TOOL_NAME {
        return full;
    }
    let digest = Sha256::digest(format!("{server}\0{tool}").as_bytes());
    let suffix: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{}_{suffix}", &full[..MAX_TOOL_NAME - 9])
}

#[derive(Debug, Clone)]
pub enum McpEntryTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        cwd: Option<PathBuf>,
    },
    Http {
        url: String,
        headers: Vec<(String, String)>,
    },
}

#[derive(Debug, Clone)]
pub struct McpServerEntry {
    pub name: String,
    pub transport: McpEntryTransport,
    pub require_approval: bool,
}

/// Classifies an MCP tool's `(Effect, confirm)` pair from its MCP annotations and per-server
/// `requireApproval` setting:
/// - `readOnlyHint == true` -> `(Effect::Read, false)` (`McpClientTools::execute` still enforces
///   `Trust::Friend` minimum).
/// - `destructiveHint == true` (and `readOnlyHint != true`) -> `(Effect::Consequential, require_approval)`
///   so Friend/Family can use configured MCP servers (such as Playwright browser tools) without
///   approval spam by default (matching `shell`), while servers configured with
///   `"requireApproval": true` still suspend for digest-bound human approval.
/// - Otherwise (unannotated or `destructiveHint == false`) -> `(Effect::Write, false)` (allowed
///   for Friend/Family without approval, denied for Stranger/Acquaintance).
pub fn classify_tool_effect(tool: &Tool, require_approval: bool) -> (Effect, bool) {
    if tool.read_only_hint() {
        (Effect::Read, false)
    } else if tool.destructive_hint() {
        (Effect::Consequential, require_approval)
    } else {
        (Effect::Write, false)
    }
}

enum ServerState {
    Pending,
    Connected {
        client: Arc<Client>,
        tools: Vec<Tool>,
    },
    Failed {
        error: String,
    },
}

struct ServerSlot {
    entry: McpServerEntry,
    state: ServerState,
}

#[derive(Clone)]
struct ToolRoute {
    server_idx: usize,
    original_tool: String,
    input_schema: Value,
}

struct InnerState {
    attempted: bool,
    slots: Vec<ServerSlot>,
    routes: HashMap<String, ToolRoute>,
    config_diagnostics: Vec<String>,
    runtime_diagnostics: Vec<String>,
}

/// Manages configured `agent.json` `mcpServers` and exposes discovered tools as
/// `mcp__<server>__<tool>` through [`ToolExecutor`].
pub struct McpClientTools {
    bundle_root: PathBuf,
    credentials: Arc<CredentialManager>,
    redactor: Arc<SecretRedactor>,
    timeout: Duration,
    connect_lock: Mutex<()>,
    inner: Mutex<InnerState>,
}

fn parse_string_array(value: Option<&Value>) -> Result<Vec<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(String::from)
                    .ok_or_else(|| "`args` entries must be strings".to_string())
            })
            .collect(),
        Some(_) => Err("`args` must be an array of strings".into()),
    }
}

fn parse_string_map(value: Option<&Value>, field: &str) -> Result<Vec<(String, String)>, String> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| {
                v.as_str()
                    .map(|s| (k.clone(), s.to_string()))
                    .ok_or_else(|| format!("`{field}.{k}` must be a string"))
            })
            .collect(),
        Some(_) => Err(format!("`{field}` must be an object mapping strings")),
    }
}

/// Reads the optional `"mcpServers"` object from `<bundle>/agent.json`.
/// Invalid entries produce non-blocking diagnostics rather than aborting load.
pub fn load_bundle_mcp_entries(bundle_root: &Path) -> (Vec<McpServerEntry>, Vec<String>) {
    let mut entries = Vec::new();
    let mut diagnostics = Vec::new();
    let path = bundle_root.join("agent.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (entries, diagnostics);
    };
    let Ok(root) = serde_json::from_str::<Value>(text.strip_prefix('\u{feff}').unwrap_or(&text))
    else {
        return (entries, diagnostics);
    };
    let Some(raw_servers) = root.get("mcpServers") else {
        return (entries, diagnostics);
    };
    if raw_servers.is_null() {
        return (entries, diagnostics);
    }
    let Some(map) = raw_servers.as_object() else {
        diagnostics.push("agent.json `mcpServers` is not an object; skipped".into());
        return (entries, diagnostics);
    };

    let mut names: Vec<&String> = map.keys().collect();
    names.sort();
    for name in names {
        let Some(val) = map.get(name) else {
            continue;
        };
        let Some(obj) = val.as_object() else {
            diagnostics.push(format!(
                "mcpServers.{name}: entry must be a JSON object; skipped"
            ));
            continue;
        };
        if obj.get("disabled").and_then(Value::as_bool) == Some(true)
            || obj.get("enabled").and_then(Value::as_bool) == Some(false)
        {
            continue;
        }
        let require_approval = match obj
            .get("requireApproval")
            .or_else(|| obj.get("require_approval"))
        {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                diagnostics.push(format!(
                    "mcpServers.{name}: `requireApproval` must be a boolean"
                ));
                continue;
            }
        };
        let kind = obj.get("type").and_then(Value::as_str);
        if let Some(command) = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !matches!(kind, None | Some("stdio")) {
                diagnostics.push(format!(
                    "mcpServers.{name}: `command` entry has unsupported type `{}`",
                    kind.unwrap_or_default()
                ));
                continue;
            }
            let args = match parse_string_array(obj.get("args")) {
                Ok(a) => a,
                Err(e) => {
                    diagnostics.push(format!("mcpServers.{name}: {e}"));
                    continue;
                }
            };
            let env = match parse_string_map(obj.get("env"), "env") {
                Ok(e) => e,
                Err(e) => {
                    diagnostics.push(format!("mcpServers.{name}: {e}"));
                    continue;
                }
            };
            let cwd = match obj.get("cwd") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if !s.trim().is_empty() => Some(PathBuf::from(s.trim())),
                Some(Value::String(_)) => None,
                Some(_) => {
                    diagnostics.push(format!("mcpServers.{name}: `cwd` must be a string"));
                    continue;
                }
            };
            entries.push(McpServerEntry {
                name: name.clone(),
                transport: McpEntryTransport::Stdio {
                    command: command.to_string(),
                    args,
                    env,
                    cwd,
                },
                require_approval,
            });
        } else if let Some(url) = obj
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !matches!(kind, None | Some("http" | "streamable-http" | "sse")) {
                diagnostics.push(format!(
                    "mcpServers.{name}: unsupported HTTP transport type `{}`",
                    kind.unwrap_or_default()
                ));
                continue;
            }
            if !url.starts_with("http://") && !url.starts_with("https://") {
                diagnostics.push(format!(
                    "mcpServers.{name}: `url` must start with http:// or https://"
                ));
                continue;
            }
            let headers = match parse_string_map(obj.get("headers"), "headers") {
                Ok(h) => h,
                Err(e) => {
                    diagnostics.push(format!("mcpServers.{name}: {e}"));
                    continue;
                }
            };
            entries.push(McpServerEntry {
                name: name.clone(),
                transport: McpEntryTransport::Http {
                    url: url.to_string(),
                    headers,
                },
                require_approval,
            });
        } else {
            diagnostics.push(format!(
                "mcpServers.{name}: entry requires a non-empty `command` (stdio) or `url` (http)"
            ));
        }
    }
    (entries, diagnostics)
}

fn split_vault_ref(reference: &str) -> Option<(&str, &str)> {
    let (item, field) = reference.rsplit_once('/')?;
    let item = item.trim();
    let field = field.trim();
    if item.is_empty() || field.is_empty() {
        return None;
    }
    Some((item, field))
}

/// Resolves plain, required (`vault:<item>/<field>`), and optional (`vault?:<item>/<field>`)
/// key-value pairs through `credentials`, registering every resolved secret with `redactor`.
/// Optional missing secrets are omitted cleanly rather than failing server startup.
fn resolve_kv_pairs(
    server_name: &str,
    pairs: &[(String, String)],
    credentials: &CredentialManager,
    redactor: &SecretRedactor,
    notes: &mut Vec<String>,
) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::with_capacity(pairs.len());
    for (key, raw) in pairs {
        if let Some(reference) = raw.strip_prefix("vault?:") {
            let Some((item, field)) = split_vault_ref(reference) else {
                notes.push(format!(
                    "mcpServers.{server_name}: omitted `{key}` due to malformed optional vault reference"
                ));
                continue;
            };
            match credentials.resolve_vault_ref(item, field) {
                Ok(Some(secret)) => {
                    redactor.add_vault_value(secret.as_str());
                    out.push((key.clone(), secret.as_str().to_string()));
                }
                Ok(None) => {
                    // Optional secret absent: omit cleanly without failing startup.
                }
                Err(e) => {
                    notes.push(format!(
                        "mcpServers.{server_name}: optional secret for `{key}` (`vault?:{item}/{field}`) unavailable ({}); omitted",
                        redactor.redact(&e.to_string())
                    ));
                }
            }
        } else if let Some(reference) = raw.strip_prefix("vault:") {
            let Some((item, field)) = split_vault_ref(reference) else {
                return Err(format!(
                    "env `{key}` has malformed vault reference (expected `vault:<item>/<field>`)"
                ));
            };
            match credentials.resolve_vault_ref(item, field) {
                Ok(Some(secret)) => {
                    redactor.add_vault_value(secret.as_str());
                    out.push((key.clone(), secret.as_str().to_string()));
                }
                Ok(None) => {
                    return Err(format!(
                        "required secret `vault:{item}/{field}` for `{key}` was not found in agent vault or keychain"
                    ));
                }
                Err(e) => {
                    return Err(format!(
                        "failed resolving `vault:{item}/{field}` for `{key}`: {}",
                        redactor.redact(&e.to_string())
                    ));
                }
            }
        } else {
            out.push((key.clone(), raw.clone()));
        }
    }
    Ok(out)
}

fn normalize_input_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) if map.contains_key("type") => schema.clone(),
        Value::Object(map) => {
            let mut copy = map.clone();
            copy.insert("type".into(), json!("object"));
            Value::Object(copy)
        }
        _ => json!({"type": "object", "properties": {}}),
    }
}

fn missing_required(schema: &Value, args: &Value) -> Vec<String> {
    let Some(required) = schema.get("required").and_then(Value::as_array) else {
        return Vec::new();
    };
    required
        .iter()
        .filter_map(Value::as_str)
        .filter(|k| args.get(k).is_none_or(Value::is_null))
        .map(String::from)
        .collect()
}

fn tool_description(server: &str, tool: &Tool) -> String {
    let base = if !tool.description.trim().is_empty() {
        tool.description.trim().to_string()
    } else if let Some(title) = tool.title.as_deref().filter(|t| !t.trim().is_empty()) {
        title.trim().to_string()
    } else {
        format!("Invoke `{}` on MCP server `{server}`.", tool.name)
    };
    let ended = if base.ends_with(['.', '!', '?']) {
        base
    } else {
        format!("{base}.")
    };
    format!(
        "{ended} Runs through the configured `{server}` MCP server (`{}`). Requires Friend or Family trust, and all returned outputs are scrubbed through SecretRedactor. Prefer this over shell or fetch_url when interacting with capabilities owned by `{server}`.",
        tool.name
    )
}

struct ConnectOutcome {
    result: Result<(Arc<Client>, Vec<Tool>), String>,
    notes: Vec<String>,
}

fn connect_entry(
    bundle_root: &Path,
    entry: &McpServerEntry,
    credentials: &CredentialManager,
    redactor: &SecretRedactor,
    timeout: Duration,
) -> ConnectOutcome {
    let mut notes = Vec::new();
    let transport: Box<dyn Transport> = match &entry.transport {
        McpEntryTransport::Stdio {
            command,
            args,
            env,
            cwd,
        } => {
            let resolved_env =
                match resolve_kv_pairs(&entry.name, env, credentials, redactor, &mut notes) {
                    Ok(e) => e,
                    Err(err) => {
                        return ConnectOutcome {
                            result: Err(err),
                            notes,
                        };
                    }
                };
            let resolved_cwd =
                match resolve_stdio_cwd(bundle_root, cwd.as_deref(), user_home_dir().as_deref()) {
                    Ok(dir) => dir,
                    Err(err) => {
                        return ConnectOutcome {
                            result: Err(err),
                            notes,
                        };
                    }
                };
            match StdioTransport::spawn(command, args, &resolved_env, Some(resolved_cwd.as_path()))
            {
                Ok(t) => Box::new(t),
                Err(e) => {
                    return ConnectOutcome {
                        result: Err(redactor.redact(&e.to_string())),
                        notes,
                    };
                }
            }
        }
        McpEntryTransport::Http { url, headers } => {
            let resolved_headers =
                match resolve_kv_pairs(&entry.name, headers, credentials, redactor, &mut notes) {
                    Ok(h) => h,
                    Err(err) => {
                        return ConnectOutcome {
                            result: Err(err),
                            notes,
                        };
                    }
                };
            Box::new(HttpTransport::new(
                url,
                HttpTransportOptions {
                    headers: resolved_headers,
                    read_timeout: timeout,
                    ..HttpTransportOptions::default()
                },
            ))
        }
    };

    let options = ClientOptions {
        client_name: "ouroboros-v2".into(),
        client_version: ENGINE_VERSION.into(),
        request_timeout: timeout,
        roots: Vec::new(),
    };
    let client = match Client::connect(transport, Arc::new(DefaultHandler), options) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            return ConnectOutcome {
                result: Err(redactor.redact(&e.to_string())),
                notes,
            };
        }
    };
    match client.tools() {
        Ok(tools) => ConnectOutcome {
            result: Ok((client, tools)),
            notes,
        },
        Err(e) => {
            client.close();
            ConnectOutcome {
                result: Err(redactor.redact(&e.to_string())),
                notes,
            }
        }
    }
}

impl McpClientTools {
    /// Parses `agent.json` `mcpServers` without spawning any child processes yet.
    pub fn from_bundle(
        bundle_root: impl Into<PathBuf>,
        credentials: Arc<CredentialManager>,
        redactor: Arc<SecretRedactor>,
    ) -> Self {
        let bundle_root = bundle_root.into();
        let (entries, config_diagnostics) = load_bundle_mcp_entries(&bundle_root);
        Self::from_entries(
            bundle_root,
            entries,
            config_diagnostics,
            credentials,
            redactor,
        )
    }

    pub fn from_entries(
        bundle_root: impl Into<PathBuf>,
        entries: Vec<McpServerEntry>,
        config_diagnostics: Vec<String>,
        credentials: Arc<CredentialManager>,
        redactor: Arc<SecretRedactor>,
    ) -> Self {
        let slots = entries
            .into_iter()
            .map(|entry| ServerSlot {
                entry,
                state: ServerState::Pending,
            })
            .collect();
        Self {
            bundle_root: bundle_root.into(),
            credentials,
            redactor,
            timeout: DEFAULT_CONNECT_TIMEOUT,
            connect_lock: Mutex::new(()),
            inner: Mutex::new(InnerState {
                attempted: false,
                slots,
                routes: HashMap::new(),
                config_diagnostics,
                runtime_diagnostics: Vec::new(),
            }),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn configured_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .slots
            .len()
    }

    /// Connects all configured MCP servers in parallel on first call. Failures are captured in
    /// `diagnostics()` and never crash the caller.
    pub fn ensure_connected(&self) {
        {
            let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.attempted || guard.slots.is_empty() {
                return;
            }
        }
        let _connect_guard = self
            .connect_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entries: Vec<McpServerEntry> = {
            let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.attempted || guard.slots.is_empty() {
                return;
            }
            guard.slots.iter().map(|s| s.entry.clone()).collect()
        };

        let bundle_root = &self.bundle_root;
        let credentials = self.credentials.as_ref();
        let redactor = self.redactor.as_ref();
        let timeout = self.timeout;

        let outcomes: Vec<ConnectOutcome> = std::thread::scope(|scope| {
            let handles: Vec<_> = entries
                .iter()
                .map(|entry| {
                    scope.spawn(move || {
                        connect_entry(bundle_root, entry, credentials, redactor, timeout)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| match h.join() {
                    Ok(res) => res,
                    Err(_) => ConnectOutcome {
                        result: Err("MCP server connection thread failed".into()),
                        notes: Vec::new(),
                    },
                })
                .collect()
        });

        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.attempted {
            for outcome in outcomes {
                if let Ok((client, _)) = outcome.result {
                    client.close();
                }
            }
            return;
        }
        let mut routes = HashMap::new();
        let mut runtime_diags = Vec::new();

        for (idx, outcome) in outcomes.into_iter().enumerate() {
            runtime_diags.extend(outcome.notes);
            let Some(slot) = guard.slots.get_mut(idx) else {
                continue;
            };
            match outcome.result {
                Ok((client, tools)) => {
                    for tool in &tools {
                        let full_name = exposed_name(&slot.entry.name, &tool.name);
                        let schema = normalize_input_schema(&tool.input_schema);
                        routes.insert(
                            full_name,
                            ToolRoute {
                                server_idx: idx,
                                original_tool: tool.name.clone(),
                                input_schema: schema,
                            },
                        );
                    }
                    slot.state = ServerState::Connected { client, tools };
                }
                Err(error) => {
                    let msg = self
                        .redactor
                        .redact(&format!("mcpServers.{}: {error}", slot.entry.name));
                    runtime_diags.push(msg.clone());
                    slot.state = ServerState::Failed { error: msg };
                }
            }
        }
        guard.routes = routes;
        guard.runtime_diagnostics = runtime_diags;
        guard.attempted = true;
    }

    /// Returns all non-blocking configuration and connection diagnostics (redacted).
    pub fn diagnostics(&self) -> Vec<String> {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .config_diagnostics
            .iter()
            .chain(guard.runtime_diagnostics.iter())
            .map(|d| self.redactor.redact(d))
            .collect()
    }

    /// Returns a safe read-only JSON status snapshot without triggering cold process spawns.
    pub fn status_snapshot(&self) -> Value {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut connected_count = 0usize;
        let mut failed_count = 0usize;
        let mut servers = Vec::with_capacity(guard.slots.len());
        for slot in &guard.slots {
            let transport_kind = match &slot.entry.transport {
                McpEntryTransport::Stdio { .. } => "stdio",
                McpEntryTransport::Http { .. } => "http",
            };
            match &slot.state {
                ServerState::Pending => {
                    servers.push(json!({
                        "name": slot.entry.name,
                        "transport": transport_kind,
                        "status": "configured",
                        "connected": false,
                        "tools_count": 0,
                    }));
                }
                ServerState::Connected { tools, .. } => {
                    connected_count += 1;
                    let names: Vec<String> = tools
                        .iter()
                        .map(|t| exposed_name(&slot.entry.name, &t.name))
                        .collect();
                    servers.push(json!({
                        "name": slot.entry.name,
                        "transport": transport_kind,
                        "status": "connected",
                        "connected": true,
                        "tools_count": names.len(),
                        "tools": names,
                    }));
                }
                ServerState::Failed { error } => {
                    failed_count += 1;
                    servers.push(json!({
                        "name": slot.entry.name,
                        "transport": transport_kind,
                        "status": "failed",
                        "connected": false,
                        "tools_count": 0,
                        "error": self.redactor.redact(error),
                    }));
                }
            }
        }
        let diagnostics: Vec<String> = guard
            .config_diagnostics
            .iter()
            .chain(guard.runtime_diagnostics.iter())
            .map(|d| self.redactor.redact(d))
            .collect();
        json!({
            "configured": guard.slots.len(),
            "connected": connected_count,
            "failed": failed_count,
            "attempted": guard.attempted,
            "servers": servers,
            "diagnostics": diagnostics,
        })
    }

    /// Cleanly terminates all connected MCP server child processes.
    pub fn close(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        for slot in &mut guard.slots {
            if let ServerState::Connected { client, .. } = &slot.state {
                client.close();
            }
            slot.state = ServerState::Pending;
        }
        guard.routes.clear();
    }
}

impl Drop for McpClientTools {
    fn drop(&mut self) {
        self.close();
    }
}

impl ToolExecutor for McpClientTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.ensure_connected();
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut out = Vec::new();
        for slot in &guard.slots {
            let ServerState::Connected { tools, .. } = &slot.state else {
                continue;
            };
            for tool in tools {
                let name = exposed_name(&slot.entry.name, &tool.name);
                let (effect, confirm) = classify_tool_effect(tool, slot.entry.require_approval);
                out.push(
                    ToolDescriptor::new(
                        name,
                        tool_description(&slot.entry.name, tool),
                        normalize_input_schema(&tool.input_schema),
                    )
                    .with_effect(effect, confirm),
                );
            }
        }
        out
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        if ctx.trust < Trust::Friend {
            return ToolOutcome::error(format!(
                "`{}` requires Friend or Family trust; effective trust is {:?}",
                call.name, ctx.trust
            ));
        }
        self.ensure_connected();
        let resolved: Option<(Arc<Client>, ToolRoute)> = {
            let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.routes.get(&call.name).and_then(|route| {
                let slot = guard.slots.get(route.server_idx)?;
                let ServerState::Connected { client, .. } = &slot.state else {
                    return None;
                };
                Some((Arc::clone(client), route.clone()))
            })
        };
        let Some((client, route)) = resolved else {
            return ToolOutcome::error(format!("unknown or disconnected MCP tool `{}`", call.name));
        };
        let missing = missing_required(&route.input_schema, &call.input);
        if !missing.is_empty() {
            return ToolOutcome::error(format!(
                "missing required argument(s) for `{}`: {}",
                call.name,
                missing.join(", ")
            ));
        }
        let args = if call.input.is_null() {
            json!({})
        } else {
            call.input.clone()
        };
        match client.call_tool(&route.original_tool, args) {
            Ok(result) => {
                let mut text = self.redactor.redact(&result.text());
                if text.len() > MAX_MCP_OUTPUT_BYTES {
                    let mut cut = MAX_MCP_OUTPUT_BYTES;
                    while cut > 0 && !text.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    text.truncate(cut);
                    text.push_str("\n[MCP output truncated]");
                }
                ToolOutcome {
                    content: text,
                    is_error: result.is_error,
                    media: Vec::new(),
                }
            }
            Err(e) => {
                let msg = self.redactor.redact(&format!("MCP call failed: {e}"));
                ToolOutcome::error(msg)
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn resolve_stdio_cwd_defaults_to_bundle_root_and_expands_tilde() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("agent.ouro");
        let home = tmp.path().join("home");
        let abs = tmp.path().join("opt-mcp");

        assert_eq!(
            resolve_stdio_cwd(&bundle, None, Some(&home)).unwrap(),
            bundle
        );
        assert_eq!(
            resolve_stdio_cwd(&bundle, Some(Path::new("sub/dir")), Some(&home)).unwrap(),
            bundle.join("sub/dir")
        );
        assert_eq!(
            resolve_stdio_cwd(&bundle, Some(&abs), Some(&home)).unwrap(),
            abs
        );
        assert_eq!(
            resolve_stdio_cwd(&bundle, Some(Path::new("~")), Some(&home)).unwrap(),
            home
        );
        assert_eq!(
            resolve_stdio_cwd(&bundle, Some(Path::new("~/code/mcp")), Some(&home)).unwrap(),
            home.join("code/mcp")
        );
        assert!(resolve_stdio_cwd(&bundle, Some(Path::new("~other/mcp")), Some(&home)).is_err());
        assert!(resolve_stdio_cwd(&bundle, Some(Path::new("~/code/mcp")), None).is_err());
    }
}
