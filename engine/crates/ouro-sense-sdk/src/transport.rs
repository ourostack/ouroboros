//! Newline-delimited framing and the transports a Sense Protocol connection can ride:
//! Unix domain socket (an AF_UNIX socket file on Windows too), Windows named pipe (client side),
//! stdio, and an in-memory duplex.

use crate::protocol::{Frame, FrameError};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One established, bidirectional byte stream.
pub struct Connection {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    /// Unblocks a reader parked in `read` so a shutdown does not wait for the peer.
    pub closer: Arc<dyn Fn() + Send + Sync>,
}

pub trait Connector: Send + Sync {
    fn connect(&self) -> io::Result<Connection>;
}

impl<F> Connector for F
where
    F: Fn() -> io::Result<Connection> + Send + Sync,
{
    fn connect(&self) -> io::Result<Connection> {
        self()
    }
}

pub struct FrameReader {
    inner: BufReader<Box<dyn Read + Send>>,
    max_frame_bytes: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("transport error: {0}")]
    Io(#[from] io::Error),
    #[error("frame exceeds {0} bytes")]
    TooLarge(usize),
    #[error(transparent)]
    Frame(#[from] FrameError),
}

impl FrameReader {
    pub fn new(reader: Box<dyn Read + Send>, max_frame_bytes: usize) -> Self {
        Self {
            inner: BufReader::new(reader),
            max_frame_bytes,
        }
    }

    /// Reads the next frame; `Ok(None)` is a clean end of stream. Blank lines are skipped.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, ReadError> {
        loop {
            let mut buf = Vec::new();
            let limit = u64::try_from(self.max_frame_bytes)
                .unwrap_or(u64::MAX)
                .saturating_add(1);
            let n = (&mut self.inner).take(limit).read_until(b'\n', &mut buf)?;
            if n == 0 {
                return Ok(None);
            }
            if buf.last() != Some(&b'\n') && buf.len() > self.max_frame_bytes {
                return Err(ReadError::TooLarge(self.max_frame_bytes));
            }
            let line = String::from_utf8_lossy(&buf);
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            return Ok(Some(Frame::parse(line)?));
        }
    }
}

pub struct FrameWriter {
    inner: Box<dyn Write + Send>,
}

impl FrameWriter {
    pub fn new(inner: Box<dyn Write + Send>) -> Self {
        Self { inner }
    }

    pub fn send(&mut self, frame: &Frame) -> io::Result<()> {
        let mut line = frame.to_line();
        line.push('\n');
        self.inner.write_all(line.as_bytes())?;
        self.inner.flush()
    }
}

/// Reader over an `mpsc` byte-chunk channel; end of stream when every sender is dropped or the
/// connection's closer has run.
pub struct ChannelReader {
    rx: Receiver<Vec<u8>>,
    pending: Vec<u8>,
    pos: usize,
    closed: Arc<AtomicBool>,
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.pending.len() {
            if self.closed.load(Ordering::SeqCst) {
                return Ok(0);
            }
            match self.rx.recv_timeout(Duration::from_millis(25)) {
                Ok(chunk) => {
                    self.pending = chunk;
                    self.pos = 0;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(0),
            }
        }
        let n = out.len().min(self.pending.len() - self.pos);
        out[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

pub struct ChannelWriter {
    tx: Sender<Vec<u8>>,
}

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tx
            .send(buf.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "peer closed"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Two connected in-memory ends. Dropping an end's writer ends the other's read.
pub fn duplex() -> (Connection, Connection) {
    let (a_tx, b_rx) = mpsc::channel();
    let (b_tx, a_rx) = mpsc::channel();
    let end = |tx: Sender<Vec<u8>>, rx: Receiver<Vec<u8>>| {
        let closed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&closed);
        Connection {
            reader: Box::new(ChannelReader {
                rx,
                pending: Vec::new(),
                pos: 0,
                closed,
            }),
            writer: Box::new(ChannelWriter { tx }),
            closer: Arc::new(move || flag.store(true, Ordering::SeqCst)),
        }
    };
    (end(a_tx, a_rx), end(b_tx, b_rx))
}

#[cfg(unix)]
pub fn unix_connector(path: std::path::PathBuf) -> impl Connector {
    move || -> io::Result<Connection> {
        let stream = std::os::unix::net::UnixStream::connect(&path)?;
        let reader = stream.try_clone()?;
        let closer = stream.try_clone()?;
        Ok(Connection {
            reader: Box::new(reader),
            writer: Box::new(stream),
            closer: Arc::new(move || {
                let _ = closer.shutdown(std::net::Shutdown::Both);
            }),
        })
    }
}

/// What a Windows `--sense-socket` value names. A pipe path and a socket file path are both
/// absolute, so they are told apart by form.
#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
enum WindowsSenseSocket {
    /// A named pipe, as its full `\\.\pipe\<name>` path: given whole, or as a bare name.
    Pipe(String),
    /// An AF_UNIX socket file on a drive, the form the daemon serves, without a `\\?\` prefix.
    File(String),
}

#[cfg(any(windows, test))]
impl WindowsSenseSocket {
    fn parse(value: &str) -> Result<Self, String> {
        const PIPES: &str = r"\\.\pipe\";
        const VERBATIM: &str = r"\\?\";
        let starts = |prefix: &str| {
            value
                .get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        };
        if starts(PIPES) {
            return Ok(Self::Pipe(value.to_string()));
        }
        // `canonicalize` answers `\\?\C:\…`.
        let path = if starts(VERBATIM) {
            &value[VERBATIM.len()..]
        } else {
            value
        };
        let b = path.as_bytes();
        if b.len() > 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
        {
            return Ok(Self::File(path.to_string()));
        }
        // A pipe name never holds a separator, so this is a path of a form AF_UNIX can't use.
        if value.contains(['\\', '/']) {
            return Err(format!(
                r"`{value}` is not a pipe name, a `\\.\pipe\` path or a socket file on a drive"
            ));
        }
        Ok(Self::Pipe(format!("{PIPES}{value}")))
    }
}

/// Client side of a Windows named pipe (`\\.\pipe\<name>`, given whole or as the bare name); a
/// pipe opens like a file. A socket file on a drive (`C:\…\sense.sock`) reaches the daemon's
/// AF_UNIX sense socket instead.
#[cfg(windows)]
pub fn pipe_connector(name: String) -> impl Connector {
    move || -> io::Result<Connection> {
        let target = WindowsSenseSocket::parse(&name)
            .map_err(|why| io::Error::new(io::ErrorKind::InvalidInput, why))?;
        let path = match target {
            WindowsSenseSocket::File(path) => {
                let stream = uds_windows::UnixStream::connect(path)?;
                let reader = stream.try_clone()?;
                let closer = stream.try_clone()?;
                return Ok(Connection {
                    reader: Box::new(reader),
                    writer: Box::new(stream),
                    closer: Arc::new(move || {
                        let _ = closer.shutdown(std::net::Shutdown::Both);
                    }),
                });
            }
            WindowsSenseSocket::Pipe(path) => path,
        };
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)?;
        let reader = file.try_clone()?;
        Ok(Connection {
            reader: Box::new(reader),
            writer: Box::new(file),
            closer: Arc::new(|| {}),
        })
    }
}

/// Spawned-plugin transport: frames on this process's stdin and stdout. One use only.
pub fn stdio_connector() -> impl Connector {
    let used = std::sync::atomic::AtomicBool::new(false);
    move || -> io::Result<Connection> {
        if used.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "stdio connection already used",
            ));
        }
        Ok(Connection {
            reader: Box::new(io::stdin()),
            writer: Box::new(io::stdout()),
            closer: Arc::new(|| {}),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::WindowsSenseSocket::{self, File, Pipe};

    #[test]
    fn a_windows_sense_socket_on_a_drive_is_a_file_and_a_name_is_a_pipe() {
        let parse = WindowsSenseSocket::parse;
        for path in [
            r"C:\Users\agent\slugger.ouro\state\sense.sock",
            "d:/b/state/sense.sock",
        ] {
            assert_eq!(parse(path), Ok(File(path.into())));
        }
        assert_eq!(
            parse(r"\\?\C:\Users\agent\state\sense.sock"),
            Ok(File(r"C:\Users\agent\state\sense.sock".into()))
        );
        for pipe in [r"\\.\pipe\ouro-sense", r"\\.\PIPE\ouro-sense"] {
            assert_eq!(parse(pipe), Ok(Pipe(pipe.into())));
        }
        for name in ["ouro-sense", "sense.sock", "C:", ""] {
            assert_eq!(parse(name), Ok(Pipe(format!(r"\\.\pipe\{name}"))));
        }
        for other in [
            r"state\sense.sock",
            r"\\?\UNC\host\share\sense.sock",
            r"\\host\pipe\ouro-sense",
            r"C:\",
        ] {
            assert!(parse(other).is_err(), "{other}");
        }
    }
}
