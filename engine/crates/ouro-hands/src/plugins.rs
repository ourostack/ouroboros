//! Agent Plugins 1.0: loader, lockfile pinning and the plugin store.
//!
//! # Plugin layout
//!
//! A plugin is a directory with a manifest at `plugin.json` or
//! `.claude-plugin/plugin.json` (both may exist only if they parse equal):
//!
//! ```json
//! {
//!   "name": "my-plugin",
//!   "version": "1.0.0",
//!   "description": "What it does",
//!   "skills": "skills",
//!   "mcpServers": {"srv": {"command": "bin/srv", "args": [], "env": {}, "cwd": "."}},
//!   "hooks": "hooks.json",
//!   "extensions": {"bot.ouro.plugin": {"contract": "computer-use/1"}}
//! }
//! ```
//!
//! * `name` is kebab-case (`a-z0-9`, single hyphens, at most 64 bytes).
//! * `skills` is a directory or a list of directories (default `skills`, which
//!   may be absent). Each holds `<name>/SKILL.md` (see [`crate::skills`]).
//! * `mcpServers` is an inline object or a relative path to a JSON file (either
//!   `{"mcpServers": {...}}` or the bare map). Servers from `mcp.json` and
//!   `.mcp.json` at the plugin root are merged in; duplicate names are errors.
//!   A server is either `{command, args, env, cwd}` or `{url, headers, type}`.
//! * `hooks` is a relative path to an existing file; the contract (`<id>/<n>`)
//!   is read from `extensions["bot.ouro.plugin"].contract` (preferred, strict
//!   Agent Plugins 1.0.0) with backwards-compatible fallback to legacy
//!   top-level `ouro.contract`.
//!
//! # Containment
//!
//! Every manifest-referenced path must be relative, with no `..`, backslash,
//! NUL, drive letter or UNC form, and must canonicalise inside the plugin root.
//! Symlinks inside skills directories and anywhere in a hashed tree are
//! rejected. Manifests and MCP files are capped at 1 MiB, tree files at 4 MiB,
//! and trees at 2000 files.
//!
//! # Pinning
//!
//! Third-party plugins are installed and loaded only through
//! `plugins.lock.json`: `{"version":1,"plugins":{"<name>":{"source","commit",
//! "sha256"}}}` where `commit` is a full 40-char lowercase hex SHA and `sha256`
//! is [`tree_digest`]. Use [`PluginStore`] to install and [`load_pinned`] to
//! load; plain [`load_plugin`] is for already-verified trees and authoring.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use ouro_core::exec::OutputOnceEnded;
use ouro_core::hooks::{HookConfigError, Hooks};
use ouro_core::redact::SecretRedactor;
use std::sync::Arc;

use crate::skills::{Skill, Source, load_skills_dir};

pub const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
pub const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_TREE_FILES: usize = 2000;
const MAX_NAME_LEN: usize = 64;
const TREE_DIGEST_MAGIC: &str = "ouro-plugin-tree/1\n";

#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    #[error("io error at {}: {message}", path.display())]
    Io { path: PathBuf, message: String },
    #[error("no plugin manifest under {}", root.display())]
    ManifestNotFound { root: PathBuf },
    #[error("both plugin.json and .claude-plugin/plugin.json exist under {} and differ", root.display())]
    AmbiguousManifest { root: PathBuf },
    #[error("{} is {size} bytes, over the {limit} byte limit", path.display())]
    ManifestTooLarge {
        path: PathBuf,
        size: u64,
        limit: u64,
    },
    #[error("invalid manifest {}: {reason}", path.display())]
    InvalidManifest { path: PathBuf, reason: String },
    #[error("invalid name `{name}`: must be kebab-case")]
    InvalidName { name: String },
    #[error("rejected path `{path}`: {reason}")]
    PathRejected { path: String, reason: String },
    #[error("{} resolves outside the plugin root", path.display())]
    PathEscape { path: PathBuf },
    #[error("symlink not allowed: {}", path.display())]
    Symlink { path: PathBuf },
    #[error("invalid skill {}: {reason}", path.display())]
    InvalidSkill { path: PathBuf, reason: String },
    #[error("duplicate skill name `{name}`")]
    DuplicateSkill { name: String },
    #[error("duplicate MCP server `{name}`")]
    DuplicateMcpServer { name: String },
    #[error("{} is {size} bytes, over the {limit} byte limit", path.display())]
    FileTooLarge {
        path: PathBuf,
        size: u64,
        limit: u64,
    },
    #[error("plugin tree has more than {limit} files")]
    TooManyFiles { limit: usize },
    #[error("unpinned plugin `{name}`: {reason}")]
    UnpinnedRef { name: String, reason: String },
    #[error("tree digest mismatch: expected {expected}, actual {actual}")]
    DigestMismatch { expected: String, actual: String },
    #[error("plugin `{name}` is already installed with a different pin")]
    AlreadyInstalled { name: String },
    #[error("plugin manifest name `{found}` does not match lockfile name `{expected}`")]
    NameMismatch { expected: String, found: String },
    #[error("git: {message}")]
    Git { message: String },
    #[error("lockfile: {reason}")]
    Lockfile { reason: String },
    #[error("invalid hooks file {}: {reason}", path.display())]
    InvalidHooks { path: PathBuf, reason: String },
}

impl PluginError {
    pub(crate) fn io(path: &Path, err: &io::Error) -> Self {
        PluginError::Io {
            path: path.to_path_buf(),
            message: err.to_string(),
        }
    }
}

/// A plain MCP server declaration, independent of any MCP client crate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpServerSpec {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plugin {
    pub name: String,
    pub version: String,
    pub description: String,
    /// Canonical plugin root.
    pub root: PathBuf,
    pub skills: Vec<Skill>,
    pub mcp_servers: Vec<McpServerSpec>,
    pub hooks: Option<PathBuf>,
    pub contract: Option<String>,
}

pub fn is_kebab_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub(crate) fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>, PluginError> {
    let size = fs::metadata(path)
        .map_err(|e| PluginError::io(path, &e))?
        .len();
    let too_large = |size| PluginError::FileTooLarge {
        path: path.to_path_buf(),
        size,
        limit,
    };
    if size > limit {
        return Err(too_large(size));
    }
    let bytes = fs::read(path).map_err(|e| PluginError::io(path, &e))?;
    if bytes.len() as u64 > limit {
        return Err(too_large(bytes.len() as u64));
    }
    Ok(bytes)
}

fn read_json(path: &Path) -> Result<Value, PluginError> {
    let bytes = read_limited(path, MAX_MANIFEST_BYTES).map_err(|e| match e {
        PluginError::FileTooLarge { path, size, limit } => {
            PluginError::ManifestTooLarge { path, size, limit }
        }
        other => other,
    })?;
    serde_json::from_slice(&bytes).map_err(|e| PluginError::InvalidManifest {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })
}

fn reject(path: &str, reason: &str) -> PluginError {
    PluginError::PathRejected {
        path: path.to_string(),
        reason: reason.to_string(),
    }
}

fn validate_rel(path: &str) -> Result<(), PluginError> {
    if path.is_empty() {
        return Err(reject(path, "empty path"));
    }
    if path.contains('\0') {
        return Err(reject(path, "contains NUL"));
    }
    if path.contains('\\') {
        return Err(reject(path, "backslashes are not allowed"));
    }
    if path.starts_with('/') {
        return Err(reject(path, "absolute path"));
    }
    if path.as_bytes().get(1) == Some(&b':') {
        return Err(reject(path, "drive-letter path"));
    }
    if path.split('/').any(|seg| seg == "..") {
        return Err(reject(path, "contains `..`"));
    }
    Ok(())
}

/// Resolve a manifest-referenced path inside `root` (which must be canonical).
fn contained(root: &Path, rel: &str) -> Result<PathBuf, PluginError> {
    validate_rel(rel)?;
    let joined = root.join(rel);
    let canonical = fs::canonicalize(&joined).map_err(|e| PluginError::io(&joined, &e))?;
    if !canonical.starts_with(root) {
        return Err(PluginError::PathEscape { path: joined });
    }
    Ok(canonical)
}

fn invalid(path: &Path, reason: impl Into<String>) -> PluginError {
    PluginError::InvalidManifest {
        path: path.to_path_buf(),
        reason: reason.into(),
    }
}

fn str_field<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
    path: &Path,
) -> Result<&'a str, PluginError> {
    obj.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(path, format!("`{key}` must be a string")))
}

fn str_list(value: Option<&Value>, what: &str, path: &Path) -> Result<Vec<String>, PluginError> {
    match value {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| invalid(path, format!("`{what}` must be an array of strings")))
            })
            .collect(),
        Some(_) => Err(invalid(
            path,
            format!("`{what}` must be an array of strings"),
        )),
    }
}

fn str_map(
    value: Option<&Value>,
    what: &str,
    path: &Path,
) -> Result<BTreeMap<String, String>, PluginError> {
    match value {
        None => Ok(BTreeMap::new()),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| {
                v.as_str()
                    .map(|s| (k.clone(), s.to_string()))
                    .ok_or_else(|| invalid(path, format!("`{what}` values must be strings")))
            })
            .collect(),
        Some(_) => Err(invalid(
            path,
            format!("`{what}` must be an object of strings"),
        )),
    }
}

fn parse_servers(
    map: &Map<String, Value>,
    path: &Path,
    root: &Path,
) -> Result<Vec<McpServerSpec>, PluginError> {
    let mut out = Vec::new();
    for (name, decl) in map {
        if name.is_empty() {
            return Err(invalid(path, "empty MCP server name"));
        }
        let obj = decl
            .as_object()
            .ok_or_else(|| invalid(path, format!("server `{name}` must be an object")))?;
        let command = obj
            .get("command")
            .map(|_| str_field(obj, "command", path).map(str::to_string))
            .transpose()?;
        let url = obj
            .get("url")
            .map(|_| str_field(obj, "url", path).map(str::to_string))
            .transpose()?;
        if command.is_some() == url.is_some() {
            return Err(invalid(
                path,
                format!("server `{name}` must have exactly one of `command` or `url`"),
            ));
        }
        let cwd = obj
            .get("cwd")
            .map(|_| str_field(obj, "cwd", path).map(str::to_string))
            .transpose()?;
        if let Some(cwd) = &cwd {
            contained(root, cwd)?;
        }
        let kind = obj
            .get("type")
            .map(|_| str_field(obj, "type", path).map(str::to_string))
            .transpose()?;
        out.push(McpServerSpec {
            name: name.clone(),
            command,
            args: str_list(obj.get("args"), "args", path)?,
            env: str_map(obj.get("env"), "env", path)?,
            cwd,
            url,
            headers: str_map(obj.get("headers"), "headers", path)?,
            kind,
        });
    }
    Ok(out)
}

fn load_manifest_value(root: &Path) -> Result<(PathBuf, Value), PluginError> {
    let candidates = [
        root.join("plugin.json"),
        root.join(".claude-plugin").join("plugin.json"),
    ];
    let mut found = Vec::new();
    for path in candidates {
        if fs::symlink_metadata(&path).is_ok() {
            let canonical = fs::canonicalize(&path).map_err(|e| PluginError::io(&path, &e))?;
            if !canonical.starts_with(root) {
                return Err(PluginError::PathEscape { path });
            }
            found.push((path.clone(), read_json(&path)?));
        }
    }
    match found.len() {
        0 => Err(PluginError::ManifestNotFound {
            root: root.to_path_buf(),
        }),
        1 => Ok(found.remove(0)),
        _ if found[0].1 == found[1].1 => Ok(found.remove(0)),
        _ => Err(PluginError::AmbiguousManifest {
            root: root.to_path_buf(),
        }),
    }
}

fn servers_from_file(file: &Path, root: &Path) -> Result<Vec<McpServerSpec>, PluginError> {
    let value = read_json(file)?;
    let map = match value.get("mcpServers") {
        Some(inner) => inner,
        None => &value,
    };
    let map = map
        .as_object()
        .ok_or_else(|| invalid(file, "`mcpServers` must be an object"))?;
    parse_servers(map, file, root)
}

/// Load and validate a plugin tree. Does not verify any pin.
pub fn load_plugin(root: &Path) -> Result<Plugin, PluginError> {
    let root = fs::canonicalize(root).map_err(|e| PluginError::io(root, &e))?;
    let (manifest_path, manifest) = load_manifest_value(&root)?;
    let obj = manifest
        .as_object()
        .ok_or_else(|| invalid(&manifest_path, "manifest must be an object"))?;

    let name = str_field(obj, "name", &manifest_path)?.to_string();
    if !is_kebab_name(&name) {
        return Err(PluginError::InvalidName { name });
    }
    let version = str_field(obj, "version", &manifest_path)?.to_string();
    if version.trim().is_empty() {
        return Err(invalid(&manifest_path, "`version` must not be empty"));
    }
    let description = str_field(obj, "description", &manifest_path)?.to_string();

    let (skill_dirs, skills_required) = match obj.get("skills") {
        None => (vec!["skills".to_string()], false),
        Some(Value::String(s)) => (vec![s.clone()], true),
        Some(Value::Array(_)) => (str_list(obj.get("skills"), "skills", &manifest_path)?, true),
        Some(_) => {
            return Err(invalid(
                &manifest_path,
                "`skills` must be a string or array",
            ));
        }
    };
    let source = Source::Plugin(name.clone());
    let mut skills: Vec<Skill> = Vec::new();
    let mut seen = BTreeSet::new();
    for rel in &skill_dirs {
        validate_rel(rel)?;
        if !skills_required && fs::symlink_metadata(root.join(rel)).is_err() {
            continue;
        }
        let dir = contained(&root, rel)?;
        if fs::symlink_metadata(root.join(rel)).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(PluginError::Symlink {
                path: root.join(rel),
            });
        }
        if !dir.is_dir() {
            return Err(invalid(
                &manifest_path,
                format!("skills path `{rel}` is not a directory"),
            ));
        }
        for skill in load_skills_dir(&dir, &source)? {
            if !seen.insert(skill.name.clone()) {
                return Err(PluginError::DuplicateSkill { name: skill.name });
            }
            skills.push(skill);
        }
    }

    let mut mcp_servers: Vec<McpServerSpec> = Vec::new();
    let mut add = |servers: Vec<McpServerSpec>| -> Result<(), PluginError> {
        for server in servers {
            if mcp_servers.iter().any(|s| s.name == server.name) {
                return Err(PluginError::DuplicateMcpServer { name: server.name });
            }
            mcp_servers.push(server);
        }
        Ok(())
    };
    match obj.get("mcpServers") {
        None => {}
        Some(Value::Object(map)) => add(parse_servers(map, &manifest_path, &root)?)?,
        Some(Value::String(rel)) => {
            let file = contained(&root, rel)?;
            add(servers_from_file(&file, &root)?)?;
        }
        Some(_) => {
            return Err(invalid(
                &manifest_path,
                "`mcpServers` must be an object or a path",
            ));
        }
    }
    for file_name in ["mcp.json", ".mcp.json"] {
        let path = root.join(file_name);
        if fs::symlink_metadata(&path).is_ok() {
            let file = contained(&root, file_name)?;
            add(servers_from_file(&file, &root)?)?;
        }
    }

    let hooks = match obj.get("hooks") {
        None => None,
        Some(Value::String(rel)) => {
            let path = contained(&root, rel)?;
            if !path.is_file() {
                return Err(invalid(
                    &manifest_path,
                    format!("hooks path `{rel}` is not a file"),
                ));
            }
            Some(path)
        }
        Some(_) => return Err(invalid(&manifest_path, "`hooks` must be a path string")),
    };

    let ext_contract = match obj.get("extensions") {
        None => None,
        Some(Value::Object(extensions)) => match extensions.get("bot.ouro.plugin") {
            None => None,
            Some(Value::Object(ouro_ext)) => match ouro_ext.get("contract") {
                None => None,
                Some(Value::String(c)) if valid_contract(c) => Some(c.clone()),
                Some(_) => {
                    return Err(invalid(
                        &manifest_path,
                        "`extensions[\"bot.ouro.plugin\"].contract` must look like `<id>/<n>`",
                    ));
                }
            },
            Some(_) => {
                return Err(invalid(
                    &manifest_path,
                    "`extensions[\"bot.ouro.plugin\"]` must be an object",
                ));
            }
        },
        Some(_) => return Err(invalid(&manifest_path, "`extensions` must be an object")),
    };

    let legacy_contract = match obj.get("ouro") {
        None => None,
        Some(Value::Object(ouro)) => match ouro.get("contract") {
            None => None,
            Some(Value::String(c)) if valid_contract(c) => Some(c.clone()),
            Some(_) => {
                return Err(invalid(
                    &manifest_path,
                    "`ouro.contract` must look like `<id>/<n>`",
                ));
            }
        },
        Some(_) => return Err(invalid(&manifest_path, "`ouro` must be an object")),
    };

    let contract = ext_contract.or(legacy_contract);

    Ok(Plugin {
        name,
        version,
        description,
        root,
        skills,
        mcp_servers,
        hooks,
        contract,
    })
}

/// Reads the hooks file `plugin` declares: `Ok(None)` when it declares none, or the file has
/// no `hooks`. Its commands run in the plugin root, which `OURO_PLUGIN_ROOT` and
/// `CLAUDE_PLUGIN_ROOT` also name, so a Claude Code plugin's `${CLAUDE_PLUGIN_ROOT}/...`
/// commands work as written. Each run is labelled `plugin:<name>`.
pub fn load_hooks(
    plugin: &Plugin,
    redactor: Arc<SecretRedactor>,
) -> Result<Option<Hooks>, PluginError> {
    let Some(path) = &plugin.hooks else {
        return Ok(None);
    };
    let bad = |reason: String| PluginError::InvalidHooks {
        path: path.clone(),
        reason,
    };
    let bytes = read_limited(path, MAX_MANIFEST_BYTES)?;
    let text = String::from_utf8(bytes).map_err(|_| bad("not UTF-8".into()))?;
    let file: Value = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    if file.as_object().is_some_and(|f| !f.contains_key("hooks")) {
        return Ok(None);
    }
    let label = format!("plugin:{}", plugin.name);
    Hooks::from_json_in(&text, &plugin.root, &label, redactor)
        .map(Some)
        .map_err(|HookConfigError::Invalid(why)| bad(why))
}

fn valid_contract(contract: &str) -> bool {
    contract.split_once('/').is_some_and(|(id, n)| {
        is_kebab_name(id) && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
    })
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    out
}

/// Files of a tree as sorted `(relative path with '/', absolute path)`,
/// excluding the root `.git` directory. Symlinks are rejected.
fn collect_files(root: &Path) -> Result<Vec<(String, PathBuf)>, PluginError> {
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) -> Result<(), PluginError> {
        for entry in fs::read_dir(dir).map_err(|e| PluginError::io(dir, &e))? {
            let entry = entry.map_err(|e| PluginError::io(dir, &e))?;
            let path = entry.path();
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| PluginError::PathRejected {
                    path: path.display().to_string(),
                    reason: "non-UTF-8 file name".into(),
                })?;
            if prefix.is_empty() && name == ".git" {
                continue;
            }
            let meta = fs::symlink_metadata(&path).map_err(|e| PluginError::io(&path, &e))?;
            if meta.file_type().is_symlink() {
                return Err(PluginError::Symlink { path });
            }
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if meta.is_dir() {
                walk(&path, &rel, out)?;
            } else if meta.is_file() {
                if meta.len() > MAX_FILE_BYTES {
                    return Err(PluginError::FileTooLarge {
                        path,
                        size: meta.len(),
                        limit: MAX_FILE_BYTES,
                    });
                }
                out.push((rel, path));
                if out.len() > MAX_TREE_FILES {
                    return Err(PluginError::TooManyFiles {
                        limit: MAX_TREE_FILES,
                    });
                }
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(root, "", &mut out)?;
    out.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    Ok(out)
}

/// Deterministic SHA-256 digest of a plugin tree, as 64 lowercase hex chars.
///
/// Byte format hashed: the ASCII magic `ouro-plugin-tree/1\n`, then for every
/// regular file sorted by its relative path bytes: the UTF-8 path with `/`
/// separators, a `0x00` byte, the file's SHA-256 as 64 lowercase hex chars and
/// a `\n`. The root `.git` directory, empty directories, executable bits and
/// timestamps are ignored. Symlinks, files over 4 MiB and trees over 2000
/// files are errors.
pub fn tree_digest(root: &Path) -> Result<String, PluginError> {
    let mut hasher = Sha256::new();
    hasher.update(TREE_DIGEST_MAGIC.as_bytes());
    for (rel, path) in collect_files(root)? {
        let bytes = read_limited(&path, MAX_FILE_BYTES)?;
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        hasher.update(hex(&Sha256::digest(&bytes)).as_bytes());
        hasher.update(b"\n");
    }
    Ok(hex(&hasher.finalize()))
}

/// One lockfile entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinEntry {
    pub source: String,
    pub commit: String,
    pub sha256: String,
}

fn unpinned(name: &str, reason: impl Into<String>) -> PluginError {
    PluginError::UnpinnedRef {
        name: name.to_string(),
        reason: reason.into(),
    }
}

fn validate_entry(name: &str, entry: &PinEntry) -> Result<(), PluginError> {
    if !is_kebab_name(name) {
        return Err(PluginError::InvalidName {
            name: name.to_string(),
        });
    }
    if !is_lower_hex(&entry.commit, 40) {
        return Err(unpinned(
            name,
            format!(
                "`{}` is not a full 40-char lowercase hex commit",
                entry.commit
            ),
        ));
    }
    if !is_lower_hex(&entry.sha256, 64) {
        return Err(unpinned(name, "sha256 must be 64 lowercase hex chars"));
    }
    if entry.source.trim().is_empty() {
        return Err(unpinned(name, "source must not be empty"));
    }
    Ok(())
}

/// `plugins.lock.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lockfile {
    pub version: u32,
    pub plugins: BTreeMap<String, PinEntry>,
}

impl Default for Lockfile {
    fn default() -> Self {
        Lockfile {
            version: 1,
            plugins: BTreeMap::new(),
        }
    }
}

impl Lockfile {
    pub fn load(path: &Path) -> Result<Lockfile, PluginError> {
        Self::parse(&read_limited(path, MAX_MANIFEST_BYTES)?)
    }

    /// [`Lockfile::load`] for a file already read.
    pub fn parse(bytes: &[u8]) -> Result<Lockfile, PluginError> {
        let lock: Lockfile = serde_json::from_slice(bytes).map_err(|e| PluginError::Lockfile {
            reason: e.to_string(),
        })?;
        if lock.version != 1 {
            return Err(PluginError::Lockfile {
                reason: format!("unsupported version {}", lock.version),
            });
        }
        for (name, entry) in &lock.plugins {
            validate_entry(name, entry)?;
        }
        Ok(lock)
    }

    /// Atomic write: temp file in the same directory, then rename.
    pub fn save(&self, path: &Path) -> Result<(), PluginError> {
        let mut text = serde_json::to_string_pretty(self).map_err(|e| PluginError::Lockfile {
            reason: e.to_string(),
        })?;
        text.push('\n');
        let tmp = path.with_extension(format!("tmp-{}", unique_suffix()));
        fs::write(&tmp, text).map_err(|e| PluginError::io(&tmp, &e))?;
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            PluginError::io(path, &e)
        })
    }

    pub fn pin(&mut self, name: &str, entry: PinEntry) -> Result<(), PluginError> {
        validate_entry(name, &entry)?;
        self.plugins.insert(name.to_string(), entry);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&PinEntry> {
        self.plugins.get(name)
    }
}

/// Recompute the tree digest and refuse a mismatch or a malformed pin.
pub fn verify_pin(plugin_root: &Path, entry: &PinEntry) -> Result<(), PluginError> {
    if !is_lower_hex(&entry.commit, 40) {
        return Err(unpinned(
            &entry.source,
            format!(
                "`{}` is not a full 40-char lowercase hex commit",
                entry.commit
            ),
        ));
    }
    let actual = tree_digest(plugin_root)?;
    if actual != entry.sha256 {
        return Err(PluginError::DigestMismatch {
            expected: entry.sha256.clone(),
            actual,
        });
    }
    Ok(())
}

fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// A directory of installed plugins: `<root>/<name>/`.
#[derive(Debug, Clone)]
pub struct PluginStore {
    root: PathBuf,
}

impl PluginStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        PluginStore { root: root.into() }
    }

    pub fn path_for(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// Verify `source_dir` against `entry`, then copy it into the store via a
    /// staging directory and a rename. A different existing pin is only
    /// replaced when `replace` is true. Returns the installed path.
    pub fn install(
        &self,
        name: &str,
        source_dir: &Path,
        entry: &PinEntry,
        replace: bool,
    ) -> Result<PathBuf, PluginError> {
        validate_entry(name, entry)?;
        verify_pin(source_dir, entry)?;
        let dest = self.path_for(name);
        if dest.exists() {
            if verify_pin(&dest, entry).is_ok() {
                return Ok(dest);
            }
            if !replace {
                return Err(PluginError::AlreadyInstalled {
                    name: name.to_string(),
                });
            }
        }
        fs::create_dir_all(&self.root).map_err(|e| PluginError::io(&self.root, &e))?;
        let stage = self
            .root
            .join(format!(".staging-{name}-{}", unique_suffix()));
        let result = self.stage_and_swap(source_dir, entry, &stage, &dest);
        if result.is_err() {
            let _ = fs::remove_dir_all(&stage);
        }
        result.map(|()| dest)
    }

    fn stage_and_swap(
        &self,
        source_dir: &Path,
        entry: &PinEntry,
        stage: &Path,
        dest: &Path,
    ) -> Result<(), PluginError> {
        fs::create_dir_all(stage).map_err(|e| PluginError::io(stage, &e))?;
        for (rel, src) in collect_files(source_dir)? {
            let target = rel
                .split('/')
                .fold(stage.to_path_buf(), |p, seg| p.join(seg));
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| PluginError::io(parent, &e))?;
            }
            fs::copy(&src, &target).map_err(|e| PluginError::io(&target, &e))?;
        }
        verify_pin(stage, entry)?;
        if dest.exists() {
            let backup = self.root.join(format!(".old-{}", unique_suffix()));
            fs::rename(dest, &backup).map_err(|e| PluginError::io(dest, &e))?;
            if let Err(e) = fs::rename(stage, dest) {
                let _ = fs::rename(&backup, dest);
                return Err(PluginError::io(dest, &e));
            }
            let _ = fs::remove_dir_all(&backup);
        } else {
            fs::rename(stage, dest).map_err(|e| PluginError::io(dest, &e))?;
        }
        Ok(())
    }
}

/// Runs git in `dir` with hooks, prompts and submodules off, and returns what it printed. A
/// download that stands still for a minute fails, so whoever asked can try it again
/// (plugins-load-on-install chose the minute on 2026-12-25; a guess, not measured).
pub fn git(dir: &Path, args: &[&str]) -> Result<String, PluginError> {
    let null_device = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let hooks = format!("core.hooksPath={null_device}");
    let output = Command::new("git")
        .args([
            "-c",
            &hooks,
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "submodule.recurse=false",
            "-c",
            "core.autocrlf=false",
            "-c",
            "http.lowSpeedLimit=1",
            "-c",
            "http.lowSpeedTime=60",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output_once_ended()
        .map_err(|e| PluginError::Git {
            message: format!("cannot run git: {e}"),
        })?;
    if !output.status.success() {
        return Err(PluginError::Git {
            message: format!(
                "`git {}` failed: {}",
                args.first().copied().unwrap_or(""),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Fetch exactly `commit` from `url` into `dest` (shallow, detached, hooks
/// disabled, no submodules) and verify `HEAD` equals the pinned commit.
pub fn fetch_pinned_git(url: &str, commit: &str, dest: &Path) -> Result<(), PluginError> {
    if !is_lower_hex(commit, 40) {
        return Err(unpinned(
            url,
            format!("`{commit}` is not a full 40-char lowercase hex commit"),
        ));
    }
    if url.trim().is_empty() || url.starts_with('-') {
        return Err(PluginError::Git {
            message: format!("refusing source `{url}`"),
        });
    }
    if dest.exists()
        && fs::read_dir(dest)
            .map_err(|e| PluginError::io(dest, &e))?
            .next()
            .is_some()
    {
        return Err(PluginError::Git {
            message: format!("destination {} is not empty", dest.display()),
        });
    }
    fs::create_dir_all(dest).map_err(|e| PluginError::io(dest, &e))?;
    let result = (|| {
        git(dest, &["init", "-q"])?;
        git(
            dest,
            &[
                "fetch",
                "-q",
                "--depth",
                "1",
                "--no-recurse-submodules",
                "--",
                url,
                commit,
            ],
        )?;
        git(dest, &["checkout", "-q", "--detach", "FETCH_HEAD"])?;
        let head = git(dest, &["rev-parse", "HEAD"])?;
        if head != commit {
            return Err(PluginError::Git {
                message: format!("fetched {head}, expected {commit}"),
            });
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(dest);
    }
    result
}

/// Verify the installed tree against its lockfile pin, then load it. This is
/// the only loader for third-party plugins.
pub fn load_pinned(
    store: &PluginStore,
    lockfile: &Lockfile,
    name: &str,
) -> Result<Plugin, PluginError> {
    let entry = lockfile
        .get(name)
        .ok_or_else(|| unpinned(name, "no entry in plugins.lock.json"))?;
    validate_entry(name, entry)?;
    let root = store.path_for(name);
    verify_pin(&root, entry)?;
    let plugin = load_plugin(&root)?;
    if plugin.name != name {
        return Err(PluginError::NameMismatch {
            expected: name.to_string(),
            found: plugin.name,
        });
    }
    Ok(plugin)
}
