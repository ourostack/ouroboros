//! The loopback listener.

#![deny(clippy::disallowed_methods)]

use crate::conn;
use crate::error::ServerError;
use crate::hub::Hub;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

const MAX_CONNECTIONS: usize = 64;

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
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    pub fn start(cfg: &ServerConfig, hub: Arc<Hub>) -> Result<Server, ServerError> {
        check_bind(cfg)?;
        let listener = TcpListener::bind(cfg.listen)?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let active = Arc::new(AtomicUsize::new(0));
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    active.fetch_sub(1, Ordering::SeqCst);
                    drop(stream);
                    continue;
                }
                let hub = Arc::clone(&hub);
                let active = Arc::clone(&active);
                std::thread::spawn(move || {
                    struct ActiveGuard(Arc<AtomicUsize>);
                    impl Drop for ActiveGuard {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                    let _guard = ActiveGuard(active);
                    conn::serve(stream, &hub);
                });
            }
        });
        Ok(Server {
            addr,
            stop,
            thread: Some(thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stops accepting; open connections are closed by the hub's shutdown.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the blocking accept.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.stop();
        }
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
