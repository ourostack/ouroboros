//! The loopback listener.

#![deny(clippy::disallowed_methods)]

use crate::conn;
use crate::error::ServerError;
use crate::hub::Hub;
use ouro_sense_sdk::accept::AcceptLoop;
use std::io::Write;
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;

const MAX_CONNECTIONS: usize = 64;
const TOO_MANY: &str = r#"{"ok":false,"problem":"too many connections are open"}"#;

/// PEM paths for `wss://`. Accepted so callers can express intent; not yet implemented.
#[derive(Debug, Clone)]
pub struct TlsConfig {
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub listen: SocketAddr,
    pub tls: Option<TlsConfig>,
}

/// Refuses configurations that would expose a plaintext listener beyond loopback.
pub fn check_bind(cfg: &ServerConfig) -> Result<(), ServerError> {
    if cfg.tls.is_some() {
        return Err(ServerError::TlsUnsupported);
    }
    if !cfg.listen.ip().is_loopback() {
        return Err(ServerError::NonLoopbackWithoutTls(cfg.listen));
    }
    Ok(())
}

pub struct Server {
    accept: AcceptLoop,
}

impl Server {
    pub fn start(cfg: &ServerConfig, hub: Arc<Hub>) -> Result<Server, ServerError> {
        check_bind(cfg)?;
        let listener = TcpListener::bind(cfg.listen)?;
        let accept = AcceptLoop::start(
            listener,
            Arc::default(),
            MAX_CONNECTIONS,
            |stream| {
                let _ = write!(
                    &*stream,
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{TOO_MANY}",
                    TOO_MANY.len()
                );
            },
            move |stream| conn::serve(stream, &hub),
        )?;
        Ok(Server { accept })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.accept.local_addr()
    }

    /// Stops accepting; open connections are closed by the hub's shutdown.
    pub fn stop(&self) {
        self.accept.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(addr: &str, tls: bool) -> ServerConfig {
        ServerConfig {
            listen: addr.parse().unwrap(),
            tls: tls.then(|| TlsConfig {
                cert: "c.pem".into(),
                key: "k.pem".into(),
            }),
        }
    }

    #[test]
    fn loopback_guard() {
        assert!(check_bind(&cfg("127.0.0.1:0", false)).is_ok());
        assert!(check_bind(&cfg("[::1]:0", false)).is_ok());
        assert!(matches!(
            check_bind(&cfg("0.0.0.0:9", false)),
            Err(ServerError::NonLoopbackWithoutTls(_))
        ));
        assert!(matches!(
            check_bind(&cfg("192.0.2.1:9", false)),
            Err(ServerError::NonLoopbackWithoutTls(_))
        ));
        assert!(matches!(
            check_bind(&cfg("127.0.0.1:0", true)),
            Err(ServerError::TlsUnsupported)
        ));
    }
}
