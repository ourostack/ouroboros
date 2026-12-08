//! Desk MCP launcher: runs the pinned Desk server under Node after verifying its hash.
//!
//! Desk needs Node >= 22.5.0 for `node:sqlite` (RFC 0001 section 5.1). A missing or old Node is
//! a Desk-specific doctor finding, never a core failure.

use crate::client::McpServerConfig;
use crate::client::TransportConfig;
use crate::error::{McpError, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

pub const MIN_NODE: NodeVersion = NodeVersion {
    major: 22,
    minor: 5,
    patch: 0,
};

/// Shape of `desk.lock.json`: the pinned Desk server build.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DeskLock {
    pub version: String,
    /// Entry script, relative to the Desk install root.
    pub entry: String,
    /// Lowercase hex SHA-256 of the entry file.
    pub sha256: String,
}

impl DeskLock {
    pub fn parse(json: &str) -> Result<Self> {
        serde_json::from_str(json)
            .map_err(|e| McpError::Desk(format!("invalid desk.lock.json: {e}")))
    }
}

pub struct DeskLaunch {
    lock: DeskLock,
    root: PathBuf,
}

impl DeskLaunch {
    pub fn new(lock: DeskLock, root: impl Into<PathBuf>) -> Self {
        Self {
            lock,
            root: root.into(),
        }
    }

    pub fn lock(&self) -> &DeskLock {
        &self.lock
    }

    fn entry_path(&self) -> Result<PathBuf> {
        let entry = Path::new(&self.lock.entry);
        let confined = !self.lock.entry.is_empty()
            && entry
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
        if !confined {
            return Err(McpError::Desk(format!(
                "lock entry `{}` must be a relative path inside the Desk root",
                self.lock.entry
            )));
        }
        Ok(self.root.join(entry))
    }

    /// Checks the pin and the entry file's SHA-256; returns the verified entry path.
    pub fn verify(&self) -> Result<PathBuf> {
        let pin = self.lock.sha256.to_ascii_lowercase();
        if pin.len() != 64 || !pin.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(McpError::Desk(
                "desk.lock.json has no valid sha256 pin; refusing to launch".into(),
            ));
        }
        let path = self.entry_path()?;
        let mut file = std::fs::File::open(&path).map_err(|e| {
            McpError::Desk(format!("cannot open Desk entry `{}`: {e}", self.lock.entry))
        })?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| McpError::Desk(format!("cannot read Desk entry: {e}")))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let actual: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if actual != pin {
            return Err(McpError::Desk(format!(
                "Desk entry hash mismatch (pinned {pin}, found {actual}); refusing to launch"
            )));
        }
        Ok(path)
    }

    /// The MCP server config that runs `node <entry>`, after verification.
    pub fn server_config(&self) -> Result<McpServerConfig> {
        let entry = self.verify()?;
        Ok(McpServerConfig {
            name: "desk".into(),
            transport: TransportConfig::Stdio {
                command: "node".into(),
                args: vec![entry.to_string_lossy().into_owned()],
                env: Vec::new(),
                cwd: Some(self.root.clone()),
            },
            trusted_read_only: true,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct NodeVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl NodeVersion {
    /// Parses `node --version` output such as `v22.5.0` or `22.12.1-nightly2024`.
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.trim().trim_start_matches('v').splitn(3, '.');
        let number = |p: Option<&str>| -> Option<u64> {
            let digits: String = p?.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        };
        Some(Self {
            major: number(parts.next())?,
            minor: number(parts.next())?,
            patch: number(parts.next())?,
        })
    }
}

impl std::fmt::Display for NodeVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// A Desk-specific doctor finding; callers report it, they never fail the core on it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeskFinding {
    #[error("Node.js was not found; Desk needs Node >= 22.5.0")]
    NodeMissing,
    #[error("Node.js {found} is too old; Desk needs >= {required}")]
    NodeTooOld { found: String, required: String },
}

impl DeskFinding {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NodeMissing => "desk.node_missing",
            Self::NodeTooOld { .. } => "desk.node_too_old",
        }
    }
}

pub trait NodeProbe {
    /// Output of `node --version`, or an error when it cannot run.
    fn version_output(&self) -> std::io::Result<String>;
}

pub struct SystemNodeProbe;

impl NodeProbe for SystemNodeProbe {
    fn version_output(&self) -> std::io::Result<String> {
        let out = Command::new("node").arg("--version").output()?;
        if !out.status.success() {
            return Err(std::io::Error::other("node --version failed"));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

pub fn probe_node(probe: &dyn NodeProbe) -> std::result::Result<NodeVersion, DeskFinding> {
    let output = probe
        .version_output()
        .map_err(|_| DeskFinding::NodeMissing)?;
    match NodeVersion::parse(&output) {
        Some(v) if v >= MIN_NODE => Ok(v),
        Some(v) => Err(DeskFinding::NodeTooOld {
            found: v.to_string(),
            required: MIN_NODE.to_string(),
        }),
        None => Err(DeskFinding::NodeTooOld {
            found: output.trim().to_string(),
            required: MIN_NODE.to_string(),
        }),
    }
}

/// Probes the `node` on PATH.
pub fn probe_system_node() -> std::result::Result<NodeVersion, DeskFinding> {
    probe_node(&SystemNodeProbe)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(std::io::Result<String>);
    impl NodeProbe for Fake {
        fn version_output(&self) -> std::io::Result<String> {
            match &self.0 {
                Ok(s) => Ok(s.clone()),
                Err(e) => Err(std::io::Error::new(e.kind(), "x")),
            }
        }
    }

    fn sha(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn launch(dir: &Path, entry: &str, pin: &str) -> DeskLaunch {
        DeskLaunch::new(
            DeskLock {
                version: "1.0.0".into(),
                entry: entry.into(),
                sha256: pin.into(),
            },
            dir,
        )
    }

    #[test]
    fn verified_entry_builds_trusted_node_config() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dist")).unwrap();
        std::fs::write(dir.path().join("dist/server.js"), b"console.log(1)").unwrap();
        let l = launch(
            dir.path(),
            "dist/server.js",
            &sha(b"console.log(1)").to_uppercase(),
        );
        let cfg = l.server_config().unwrap();
        assert_eq!(cfg.name, "desk");
        assert!(cfg.trusted_read_only);
        let TransportConfig::Stdio {
            command, args, cwd, ..
        } = cfg.transport
        else {
            unreachable!()
        };
        assert_eq!(command, "node");
        assert_eq!(args.len(), 1);
        assert!(args[0].ends_with("server.js"));
        assert_eq!(cwd.as_deref(), Some(dir.path()));
    }

    #[test]
    fn mismatch_missing_pin_and_escape_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("s.js"), b"tampered").unwrap();
        let err = launch(dir.path(), "s.js", &sha(b"original"))
            .verify()
            .unwrap_err();
        assert!(matches!(&err, McpError::Desk(m) if m.contains("mismatch")));
        for pin in ["", "abc"] {
            let e = launch(dir.path(), "s.js", pin).verify().unwrap_err();
            assert!(matches!(&e, McpError::Desk(m) if m.contains("pin")));
        }
        for entry in ["../s.js", "/etc/passwd", ""] {
            assert!(
                launch(dir.path(), entry, &sha(b"tampered"))
                    .verify()
                    .is_err(),
                "{entry}"
            );
        }
        assert!(launch(dir.path(), "nope.js", &sha(b"x")).verify().is_err());
    }

    #[test]
    fn lock_file_shape_parses() {
        let l = DeskLock::parse(r#"{"version":"1.2.3","entry":"a.js","sha256":"00"}"#).unwrap();
        assert_eq!(l.version, "1.2.3");
        assert!(DeskLock::parse("{}").is_err());
    }

    #[test]
    fn node_probe_findings() {
        let ok = probe_node(&Fake(Ok("v22.5.0\n".into()))).unwrap();
        assert_eq!(ok, MIN_NODE);
        assert!(probe_node(&Fake(Ok("v24.1.3".into()))).is_ok());
        assert_eq!(
            probe_node(&Fake(Ok("v22.4.9".into()))),
            Err(DeskFinding::NodeTooOld {
                found: "22.4.9".into(),
                required: "22.5.0".into()
            })
        );
        assert!(matches!(
            probe_node(&Fake(Ok("v18.19.0".into()))),
            Err(DeskFinding::NodeTooOld { .. })
        ));
        assert_eq!(
            probe_node(&Fake(Err(std::io::ErrorKind::NotFound.into()))),
            Err(DeskFinding::NodeMissing)
        );
        let garbled = probe_node(&Fake(Ok("banana".into()))).unwrap_err();
        assert_eq!(garbled.code(), "desk.node_too_old");
        assert_eq!(DeskFinding::NodeMissing.code(), "desk.node_missing");
        assert!(DeskFinding::NodeMissing.to_string().contains("22.5.0"));
    }

    #[test]
    fn version_parsing_tolerates_suffixes() {
        assert_eq!(
            NodeVersion::parse("v22.12.1-nightly2024"),
            Some(NodeVersion {
                major: 22,
                minor: 12,
                patch: 1
            })
        );
        assert_eq!(NodeVersion::parse("22.5"), None);
    }
}
