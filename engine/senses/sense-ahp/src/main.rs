//! Thin CLI shell around the `sense_ahp` library. Arguments only; no environment variables.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

use ouro_sense_sdk::NullSink;
use ouro_sense_sdk::transport::{Connector, stdio_connector};
use sense_ahp::{AhpSense, AhpSenseConfig, ServerConfig, TlsConfig};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

struct Args {
    socket: Option<PathBuf>,
    stdio: bool,
    token_file: PathBuf,
    listen: SocketAddr,
    working_dirs: Vec<String>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    state_file: Option<PathBuf>,
    staging_dir: Option<PathBuf>,
}

const USAGE: &str = "usage: sense-ahp (--sense-socket <path> | --stdio) --token-file <path> \
[--listen 127.0.0.1:<port>] [--working-dir <path>]... [--tls-cert <pem> --tls-key <pem>] \
[--state-file <path>] [--staging-dir <path>]\n  --state-file keeps sessions and chats across restarts\n  \
--staging-dir is where attached files are staged for the host; without it, \
<bundle>/state/senses/ahp-staging for a state file in <bundle>/state/senses/ahp/, else \
ahp-staging beside the state file";

fn parse(args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args {
        socket: None,
        stdio: false,
        token_file: PathBuf::new(),
        listen: "127.0.0.1:0".parse().map_err(|e| format!("{e}"))?,
        working_dirs: Vec::new(),
        tls_cert: None,
        tls_key: None,
        state_file: None,
        staging_dir: None,
    };
    let mut have_token = false;
    let mut it = args;
    while let Some(flag) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match flag.as_str() {
            "--sense-socket" => a.socket = Some(value("--sense-socket")?.into()),
            "--stdio" => a.stdio = true,
            "--token-file" => {
                a.token_file = value("--token-file")?.into();
                have_token = true;
            }
            "--listen" => {
                a.listen = value("--listen")?
                    .parse()
                    .map_err(|e| format!("--listen: {e}"))?;
            }
            "--working-dir" => a.working_dirs.push(value("--working-dir")?),
            "--tls-cert" => a.tls_cert = Some(value("--tls-cert")?.into()),
            "--tls-key" => a.tls_key = Some(value("--tls-key")?.into()),
            "--state-file" => a.state_file = Some(value("--state-file")?.into()),
            "--staging-dir" => a.staging_dir = Some(value("--staging-dir")?.into()),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if a.socket.is_some() == a.stdio {
        return Err("pass exactly one of --sense-socket or --stdio".into());
    }
    if !have_token {
        return Err("--token-file is required".into());
    }
    if a.tls_cert.is_some() != a.tls_key.is_some() {
        return Err("--tls-cert and --tls-key go together".into());
    }
    Ok(a)
}

fn connector(a: &Args) -> Result<Arc<dyn Connector>, String> {
    if a.stdio {
        return Ok(Arc::new(stdio_connector()));
    }
    let path = a.socket.clone().unwrap_or_default();
    #[cfg(unix)]
    {
        Ok(Arc::new(ouro_sense_sdk::transport::unix_connector(path)))
    }
    #[cfg(windows)]
    {
        Ok(Arc::new(ouro_sense_sdk::transport::pipe_connector(
            path.to_string_lossy().into_owned(),
        )))
    }
}

fn run() -> Result<(), String> {
    let a = parse(std::env::args().skip(1)).map_err(|e| format!("{e}\n{USAGE}"))?;
    let token = std::fs::read_to_string(&a.token_file)
        .map_err(|e| format!("cannot read {}: {e}", a.token_file.display()))?;
    let mut cfg = AhpSenseConfig::new(token.trim(), a.listen);
    cfg.server = ServerConfig {
        listen: a.listen,
        tls: a
            .tls_cert
            .clone()
            .zip(a.tls_key.clone())
            .map(|(cert, key)| TlsConfig { cert, key }),
    };
    cfg.hub.working_directories = a.working_dirs.clone();
    cfg.hub.state_file = a.state_file.clone();
    cfg.hub.staging_dir = a.staging_dir.clone();
    let sense =
        AhpSense::start(cfg, connector(&a)?, Arc::new(NullSink)).map_err(|e| e.to_string())?;
    let addr = sense.local_addr();
    eprintln!("sense-ahp listening on ws://{addr} (health: http://{addr}/health)");
    loop {
        if let Some(reason) = sense.wait_for_shutdown_request(Duration::from_secs(1)) {
            eprintln!("sense-ahp stopping: {reason}");
            break;
        }
    }
    sense.shutdown();
    Ok(())
}

fn main() {
    if ouro_sense_sdk::sense_version_asked!() {
        return;
    }
    if let Err(e) = run() {
        eprintln!("sense-ahp: {e}");
        std::process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> impl Iterator<Item = String> {
        list.iter()
            .map(|s| (*s).to_string())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn parses_a_full_command_line() {
        let a = parse(args(&[
            "--stdio",
            "--token-file",
            "t",
            "--listen",
            "127.0.0.1:9",
            "--working-dir",
            "/a",
            "--working-dir",
            "/b",
            "--state-file",
            "/state/ahp.json",
            "--staging-dir",
            "/state/ahp-staging",
        ]))
        .unwrap();
        assert!(a.stdio && a.socket.is_none());
        assert_eq!(a.listen.port(), 9);
        assert_eq!(a.working_dirs, ["/a", "/b"]);
        assert_eq!(a.state_file, Some(PathBuf::from("/state/ahp.json")));
        assert_eq!(a.staging_dir, Some(PathBuf::from("/state/ahp-staging")));
        let a = parse(args(&["--stdio", "--token-file", "t"])).unwrap();
        assert!(a.state_file.is_none(), "without the flag nothing is saved");
        assert!(a.staging_dir.is_none());
    }

    #[test]
    fn rejects_bad_command_lines() {
        for bad in [
            &["--token-file", "t"][..],
            &["--stdio", "--sense-socket", "s", "--token-file", "t"],
            &["--stdio"],
            &["--stdio", "--token-file", "t", "--tls-cert", "c"],
            &["--stdio", "--token-file", "t", "--bogus"],
            &["--stdio", "--token-file"],
            &["--stdio", "--token-file", "t", "--listen", "nope"],
            &["--stdio", "--token-file", "t", "--state-file"],
            &["--stdio", "--token-file", "t", "--staging-dir"],
        ] {
            assert!(parse(args(bad)).is_err(), "{bad:?}");
        }
    }
}
