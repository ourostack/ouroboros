//! Server configuration: the common `{"mcpServers": {...}}` shape plus `vault:` secret references.

use crate::error::{McpError, Result};
use serde_json::Value;
use std::fmt;
use std::path::PathBuf;

/// Resolves `vault:<domain>/<field>` references. Implemented by the credential vault layer.
pub trait SecretResolver: Send + Sync {
    fn resolve(&self, domain: &str, field: &str) -> Result<String>;
}

/// Resolver for configs that carry no vault references; any reference is an error.
pub struct NoSecrets;

impl SecretResolver for NoSecrets {
    fn resolve(&self, domain: &str, field: &str) -> Result<String> {
        Err(McpError::Config(format!(
            "no secret resolver configured for vault:{domain}/{field}"
        )))
    }
}

#[derive(Clone, PartialEq)]
pub enum TransportConfig {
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

// Values may be literal secrets, so Debug shows names only.
impl fmt::Debug for TransportConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdio {
                command,
                args,
                env,
                cwd,
            } => f
                .debug_struct("Stdio")
                .field("command", command)
                .field("args", args)
                .field("env", &env.iter().map(|(k, _)| k).collect::<Vec<_>>())
                .field("cwd", cwd)
                .finish(),
            Self::Http { url, headers } => f
                .debug_struct("Http")
                .field("url", url)
                .field(
                    "headers",
                    &headers.iter().map(|(k, _)| k).collect::<Vec<_>>(),
                )
                .finish(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpServerConfig {
    pub name: String,
    pub transport: TransportConfig,
    /// The operator vouches that this server's `readOnlyHint` annotations are honest.
    pub trusted_read_only: bool,
}

impl McpServerConfig {
    pub fn stdio(name: &str, command: &str, args: &[&str]) -> Self {
        Self {
            name: name.into(),
            transport: TransportConfig::Stdio {
                command: command.into(),
                args: args.iter().map(|s| s.to_string()).collect(),
                env: Vec::new(),
                cwd: None,
            },
            trusted_read_only: false,
        }
    }

    pub fn http(name: &str, url: &str) -> Self {
        Self {
            name: name.into(),
            transport: TransportConfig::Http {
                url: url.into(),
                headers: Vec::new(),
            },
            trusted_read_only: false,
        }
    }

    /// The transport with every `vault:` reference replaced by its secret.
    pub fn resolved(&self, secrets: &dyn SecretResolver) -> Result<TransportConfig> {
        Ok(match &self.transport {
            TransportConfig::Stdio {
                command,
                args,
                env,
                cwd,
            } => TransportConfig::Stdio {
                command: command.clone(),
                args: args.clone(),
                env: resolve_pairs(env, secrets)?,
                cwd: cwd.clone(),
            },
            TransportConfig::Http { url, headers } => TransportConfig::Http {
                url: url.clone(),
                headers: resolve_pairs(headers, secrets)?,
            },
        })
    }
}

fn resolve_pairs(
    pairs: &[(String, String)],
    secrets: &dyn SecretResolver,
) -> Result<Vec<(String, String)>> {
    pairs
        .iter()
        .map(|(k, v)| Ok((k.clone(), resolve_value(v, secrets)?)))
        .collect()
}

/// Plain values pass through; `vault:<domain>/<field>` goes to the resolver.
pub fn resolve_value(value: &str, secrets: &dyn SecretResolver) -> Result<String> {
    let Some(reference) = value.strip_prefix("vault:") else {
        return Ok(value.to_string());
    };
    match reference.split_once('/') {
        Some((domain, field)) if !domain.is_empty() && !field.is_empty() => {
            secrets.resolve(domain, field)
        }
        _ => Err(McpError::Config(format!(
            "malformed secret reference `vault:{reference}` (expected vault:<domain>/<field>)"
        ))),
    }
}

/// Parses `{"mcpServers": {"name": {...}}}`; stdio entries have `command`, HTTP entries `url`.
pub fn parse_mcp_servers(json: &str) -> Result<Vec<McpServerConfig>> {
    let root: Value = serde_json::from_str(json)
        .map_err(|e| McpError::Config(format!("invalid MCP config JSON: {e}")))?;
    let servers = root
        .get("mcpServers")
        .and_then(Value::as_object)
        .ok_or_else(|| McpError::Config("missing `mcpServers` object".into()))?;
    servers
        .iter()
        .map(|(name, entry)| parse_entry(name, entry))
        .collect()
}

fn parse_entry(name: &str, entry: &Value) -> Result<McpServerConfig> {
    let bad = |m: &str| McpError::Config(format!("server `{name}`: {m}"));
    let obj = entry
        .as_object()
        .ok_or_else(|| bad("entry is not an object"))?;
    let kind = obj.get("type").and_then(Value::as_str);
    let trusted_read_only = obj
        .get("trusted_read_only")
        .or_else(|| obj.get("trustedReadOnly"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let transport = if let Some(command) = obj.get("command").and_then(Value::as_str) {
        if !matches!(kind, None | Some("stdio")) {
            return Err(bad("`command` entries must have type `stdio`"));
        }
        TransportConfig::Stdio {
            command: command.to_string(),
            args: string_array(obj.get("args")).ok_or_else(|| bad("`args` must be strings"))?,
            env: string_map(obj.get("env")).ok_or_else(|| bad("`env` must map to strings"))?,
            cwd: obj.get("cwd").and_then(Value::as_str).map(PathBuf::from),
        }
    } else if let Some(url) = obj.get("url").and_then(Value::as_str) {
        if !matches!(kind, None | Some("http" | "streamable-http" | "sse")) {
            return Err(bad("unsupported transport type"));
        }
        if crate::util::Url::parse(url).is_none() {
            return Err(bad("`url` must be an absolute http(s) URL"));
        }
        TransportConfig::Http {
            url: url.to_string(),
            headers: string_map(obj.get("headers"))
                .ok_or_else(|| bad("`headers` must map to strings"))?,
        }
    } else {
        return Err(bad("needs `command` or `url`"));
    };
    Ok(McpServerConfig {
        name: name.to_string(),
        transport,
        trusted_read_only,
    })
}

fn string_array(v: Option<&Value>) -> Option<Vec<String>> {
    match v {
        None => Some(Vec::new()),
        Some(Value::Array(a)) => a.iter().map(|x| x.as_str().map(String::from)).collect(),
        Some(_) => None,
    }
}

fn string_map(v: Option<&Value>) -> Option<Vec<(String, String)>> {
    match v {
        None => Some(Vec::new()),
        Some(Value::Object(m)) => m
            .iter()
            .map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
            .collect(),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed;
    impl SecretResolver for Fixed {
        fn resolve(&self, domain: &str, field: &str) -> Result<String> {
            Ok(format!("secret-of-{domain}-{field}"))
        }
    }

    #[test]
    fn parses_stdio_and_http_entries() {
        let cfg = parse_mcp_servers(
            r#"{"mcpServers": {
              "fs": {"command": "node", "args": ["a.js"], "env": {"K": "vault:gh/token"}, "cwd": "/w", "trusted_read_only": true},
              "web": {"url": "https://x.example/mcp", "type": "streamable-http", "headers": {"Authorization": "Bearer t"}},
              "legacy": {"url": "http://127.0.0.1:9/sse", "type": "sse"}
            }}"#,
        )
        .unwrap();
        assert_eq!(cfg.len(), 3);
        let fs = cfg.iter().find(|c| c.name == "fs").unwrap();
        assert!(fs.trusted_read_only);
        assert!(
            matches!(&fs.transport, TransportConfig::Stdio { command, args, .. } if command == "node" && args == &["a.js"])
        );
        let web = cfg.iter().find(|c| c.name == "web").unwrap();
        assert!(!web.trusted_read_only);
        assert!(
            matches!(&web.transport, TransportConfig::Http { headers, .. } if headers.len() == 1)
        );
    }

    #[test]
    fn rejects_bad_entries() {
        for bad in [
            r#"{}"#,
            r#"{"mcpServers": {"a": {}}}"#,
            r#"{"mcpServers": {"a": {"command": "x", "args": [1]}}}"#,
            r#"{"mcpServers": {"a": {"url": "ftp://x"}}}"#,
            r#"{"mcpServers": {"a": {"url": "http://x", "type": "websocket"}}}"#,
            r#"{"mcpServers": {"a": 3}}"#,
            "not json",
        ] {
            assert!(
                matches!(parse_mcp_servers(bad), Err(McpError::Config(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn resolves_vault_refs_without_leaking_in_debug() {
        let mut cfg = McpServerConfig::stdio("s", "node", &[]);
        if let TransportConfig::Stdio { env, .. } = &mut cfg.transport {
            env.push(("TOKEN".into(), "vault:github/pat".into()));
            env.push(("PLAIN".into(), "v".into()));
        }
        let TransportConfig::Stdio { env, .. } = cfg.resolved(&Fixed).unwrap() else {
            unreachable!()
        };
        assert_eq!(env[0].1, "secret-of-github-pat");
        assert_eq!(env[1].1, "v");
        let dbg = format!("{:?}", cfg.resolved(&Fixed).unwrap());
        assert!(!dbg.contains("secret-of"));
        assert!(cfg.resolved(&NoSecrets).is_err());
        assert!(resolve_value("vault:nofield", &Fixed).is_err());
    }
}
