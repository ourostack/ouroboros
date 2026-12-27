//! A TCP stream that is safe to read with a short timeout, over and over.

use std::io::{Error, ErrorKind, Read, Result, Write};
use std::net::TcpStream;

/// Windows can answer a read that times out just as data arrives with `WSA_IO_PENDING`
/// ("Overlapped I/O operation is in progress"), and the data is gone: seen on `windows-latest`
/// and `windows-2022` (#3590). So this waits with a peek, which takes nothing, and reads only
/// what is already there.
#[derive(Debug)]
pub struct PolledStream(TcpStream);

impl PolledStream {
    pub fn new(stream: TcpStream) -> Self {
        Self(stream)
    }

    /// The stream itself, to set timeouts or shut it down. Reading from it directly can lose data.
    pub fn get_ref(&self) -> &TcpStream {
        &self.0
    }
}

/// Waits, for as long as the stream's read timeout, until it has something to read: `true` for
/// data, `false` for its end. It takes nothing. "Nothing yet" is `WouldBlock` or `TimedOut`.
pub fn wait(stream: &TcpStream) -> Result<bool> {
    stream.peek(&mut [0]).map(|n| n > 0).map_err(quiet)
}

impl Read for PolledStream {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        wait(&self.0)?;
        self.0.read(buf)
    }
}

impl Write for PolledStream {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> Result<()> {
        self.0.flush()
    }
}

/// A peek that ended early took nothing, so it only means "nothing yet". `WSAEINTR` was seen on
/// the read after a `WSA_IO_PENDING` one, never yet on a peek.
fn quiet(e: Error) -> Error {
    const WSA_IO_PENDING: i32 = 997;
    const WSAEINTR: i32 = 10004;
    match e.raw_os_error() {
        Some(WSA_IO_PENDING | WSAEINTR) => ErrorKind::WouldBlock.into(),
        _ => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[test]
    fn windows_ending_a_peek_early_is_only_a_quiet_moment() {
        for early in [997, 10004] {
            let e = quiet(Error::from_raw_os_error(early));
            assert_eq!(e.kind(), ErrorKind::WouldBlock);
        }
        let gone = quiet(ErrorKind::ConnectionReset.into());
        assert_eq!(gone.kind(), ErrorKind::ConnectionReset);
    }
}
