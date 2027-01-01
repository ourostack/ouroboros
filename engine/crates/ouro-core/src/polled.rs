//! A TCP stream that is safe to read with a short timeout, over and over.

#![deny(clippy::disallowed_methods)]

use std::io::{Read, Result, Write};
use std::net::TcpStream;
use std::sync::Arc;

/// Windows can answer a read that times out just as data arrives with `WSA_IO_PENDING`
/// ("Overlapped I/O operation is in progress"), and the data is gone: seen on `windows-latest`
/// and `windows-2022` (#3590). So this waits first, and reads only what is already there.
#[derive(Debug)]
pub struct PolledStream(Arc<TcpStream>);

impl PolledStream {
    pub fn new(stream: impl Into<Arc<TcpStream>>) -> Self {
        Self(stream.into())
    }

    /// The stream itself, to set timeouts or shut it down. Reading from it directly can lose data.
    pub fn get_ref(&self) -> &TcpStream {
        &self.0
    }
}

/// Waits, for as long as the stream's read timeout, until it has something to read: `true` for
/// data, `false` for its end. It takes nothing. "Nothing yet" is `WouldBlock` or `TimedOut`,
/// and on Windows so is a stream whose own receiving half this process has shut down.
/// `Interrupted` is passed to the caller, not turned into an end of stream.
pub fn wait(stream: &TcpStream) -> Result<bool> {
    #[cfg(windows)]
    until_ready(stream)?;
    stream.peek(&mut [0]).map(|n| n > 0)
}

/// Asks Windows when the stream is ready, so that no read or peek of it ever times out. Carrying on
/// after a peek that ended with `WSA_IO_PENDING` crashed the process on `windows-latest` (#4181).
#[cfg(windows)]
fn until_ready(stream: &TcpStream) -> Result<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let timeout = stream
        .read_timeout()?
        .map(Timespec::try_from)
        .transpose()
        .map_err(std::io::Error::other)?;
    match poll(&mut [PollFd::new(stream, PollFlags::IN)], timeout.as_ref())? {
        0 => Err(std::io::ErrorKind::WouldBlock.into()),
        _ => Ok(()),
    }
}

impl Read for PolledStream {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        wait(&self.0)?;
        (&*self.0).read(buf)
    }
}

impl Write for PolledStream {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        // WebSocket writers retain buffered frames on an error, but their callers may
        // disconnect. Retry an interrupted syscall here, before it looks like a lost link.
        loop {
            match (&*self.0).write(buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }

    fn flush(&mut self) -> Result<()> {
        (&*self.0).flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;
    use std::net::{Shutdown, TcpListener};
    use std::time::Duration;

    #[test]
    fn it_reads_what_comes_times_out_on_nothing_and_sees_the_end() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut stream = PolledStream::new(listener.accept().unwrap().0);
        let short = Some(Duration::from_millis(5));
        stream.get_ref().set_read_timeout(short).unwrap();
        let mut buf = [0; 8];
        let nothing = stream.read(&mut buf).unwrap_err().kind();
        assert!(matches!(
            nothing,
            ErrorKind::WouldBlock | ErrorKind::TimedOut
        ));

        stream.get_ref().set_read_timeout(None).unwrap();
        peer.write_all(b"hello").unwrap();
        assert!(wait(stream.get_ref()).unwrap());
        peer.shutdown(Shutdown::Write).unwrap();
        let mut heard = vec![];
        stream.read_to_end(&mut heard).unwrap();
        assert_eq!(heard, b"hello");
        assert!(!wait(stream.get_ref()).unwrap());

        stream.write_all(b"bye").unwrap();
        stream.flush().unwrap();
        peer.read_exact(&mut buf[..3]).unwrap();
        assert_eq!(&buf[..3], b"bye");
    }
}
