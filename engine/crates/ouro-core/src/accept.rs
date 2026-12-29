//! The accept loop the loopback HTTP servers share: one thread per connection up to a limit, and
//! a stop that always ends.

use std::io;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

/// The pause before trying again when the system refuses a connection, on either side.
const RETRY: Duration = Duration::from_millis(10);

/// Listens on `addr`, refusing any address that isn't loopback.
pub fn bind_loopback(addr: &str) -> io::Result<TcpListener> {
    let say = |e: io::Error, what: &str| io::Error::new(e.kind(), format!("{what} `{addr}`: {e}"));
    let resolved: Vec<SocketAddr> = addr
        .to_socket_addrs()
        .map_err(|e| say(e, "cannot resolve"))?
        .collect();
    if resolved.is_empty() || resolved.iter().any(|a| !a.ip().is_loopback()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to bind non-loopback address `{addr}`"),
        ));
    }
    TcpListener::bind(resolved.as_slice()).map_err(|e| say(e, "cannot bind"))
}

/// Keeps programs started from now on from getting a copy of `stream`, and returns a second handle
/// to end it with.
///
/// On Windows a program gets a copy of every accepted connection open when it starts. The client
/// then sees no end until that program exits, and its exit resets the connection, which throws
/// away what the client hasn't read yet (#5105). A program can still start between the accept and
/// this call, so the loop also ends each connection itself: a shutdown reaches every copy.
fn unshared(stream: &TcpStream) -> io::Result<TcpStream> {
    #[cfg(windows)]
    socket2::SockRef::from(stream).set_no_inherit(true)?;
    stream.try_clone()
}

/// A listener served on its own thread until [`AcceptLoop::stop`].
pub struct AcceptLoop {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl AcceptLoop {
    /// Runs `serve` on a thread of its own for each connection, or `refuse` in place of it while
    /// `max` are being served. Once `stop` is set no further connection is served.
    pub fn start(
        listener: TcpListener,
        stop: Arc<AtomicBool>,
        max: usize,
        refuse: impl Fn(TcpStream) + Send + 'static,
        serve: impl Fn(TcpStream) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        struct Serving(Arc<AtomicUsize>);
        impl Drop for Serving {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let addr = listener.local_addr()?;
        let stopped = Arc::clone(&stop);
        let serve = Arc::new(serve);
        let active = Arc::new(AtomicUsize::new(0));
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(stream) = stream else {
                    std::thread::sleep(RETRY);
                    continue;
                };
                let Ok(closing) = unshared(&stream) else {
                    continue;
                };
                let busy = active.fetch_add(1, Ordering::SeqCst) >= max;
                let serving = Serving(Arc::clone(&active));
                if busy {
                    refuse(stream);
                    let _ = closing.shutdown(Shutdown::Write);
                    continue;
                }
                let serve = Arc::clone(&serve);
                std::thread::spawn(move || {
                    let _serving = serving;
                    serve(stream);
                    let _ = closing.shutdown(Shutdown::Write);
                });
            }
        });
        Ok(Self {
            addr,
            stop,
            thread: Mutex::new(Some(thread)),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stops accepting and returns once the listener is closed. Connections being served finish
    /// on their own.
    pub fn stop(&self) {
        self.stop_waking(|addr| TcpStream::connect_timeout(addr, Duration::from_millis(200)));
    }

    /// Only a connection wakes a blocked `accept`, and the system can refuse one, for example
    /// while every outgoing port is taken, so this tries until one gets through.
    fn stop_waking(&self, mut wake: impl FnMut(&SocketAddr) -> io::Result<TcpStream>) {
        self.stop.store(true, Ordering::SeqCst);
        // Held to the end, so a second caller also returns only once the listener is closed.
        let mut thread = self.thread.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(thread) = thread.take() {
            while !thread.is_finished() && wake(&self.addr).is_err() {
                std::thread::sleep(RETRY);
            }
            let _ = thread.join();
        }
    }
}

impl Drop for AcceptLoop {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn answering(max: usize) -> AcceptLoop {
        AcceptLoop::start(
            bind_loopback("127.0.0.1:0").unwrap(),
            Arc::default(),
            max,
            |mut stream| stream.write_all(b"busy").unwrap(),
            |mut stream| {
                stream.write_all(b"hello").unwrap();
                let _ = stream.read(&mut [0]);
            },
        )
        .unwrap()
    }

    #[test]
    fn a_stop_whose_first_connections_are_refused_still_ends() {
        // Held by the loop as its listener is, so it is let go when the listener is closed.
        let held = Arc::new(());
        let with_listener = Arc::clone(&held);
        let accept = AcceptLoop::start(
            bind_loopback("127.0.0.1:0").unwrap(),
            Arc::default(),
            1,
            move |_| drop(Arc::clone(&with_listener)),
            drop,
        )
        .unwrap();
        let mut tries = 0;
        accept.stop_waking(|addr| {
            tries += 1;
            if tries < 4 {
                return Err(io::ErrorKind::AddrNotAvailable.into());
            }
            TcpStream::connect(addr)
        });
        assert_eq!(tries, 4);
        // Connecting would not show it: a program another test is starting can hold a copy of the
        // listener for a moment, and the port still answers.
        assert_eq!(Arc::strong_count(&held), 1, "closed");
        accept.stop();
    }

    #[test]
    fn a_connection_past_the_limit_is_refused_and_the_place_comes_back() {
        let accept = answering(1);
        let greeting = |stream: &mut TcpStream| {
            let mut said = [0; 4];
            stream.read_exact(&mut said).unwrap();
            said
        };
        let connect = || TcpStream::connect(accept.local_addr()).unwrap();
        let mut first = connect();
        assert_eq!(&greeting(&mut first), b"hell");
        assert_eq!(&greeting(&mut connect()), b"busy");
        drop(first);
        while &greeting(&mut connect()) == b"busy" {}
    }

    /// A program that outlives the test's connections; it ends when its input closes.
    fn program() -> std::process::Child {
        let name = if cfg!(windows) { "sort" } else { "cat" };
        std::process::Command::new(name)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    fn whole_reply(accept: &AcceptLoop) -> io::Result<String> {
        let mut client = TcpStream::connect(accept.local_addr())?;
        client.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut said = String::new();
        client.read_to_string(&mut said).map(|_| said)
    }

    #[test]
    fn a_program_started_while_a_connection_is_served_gets_no_copy_of_it() {
        let listener = bind_loopback("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let (mut served, _) = listener.accept().unwrap();
        let second = unshared(&served).unwrap();
        let mut program = program();
        served.write_all(b"hello").unwrap();
        // With no shutdown, the client sees the end only once every copy is closed.
        drop((served, second));
        let mut said = String::new();
        let read = client.read_to_string(&mut said);
        program.kill().unwrap();
        program.wait().unwrap();
        // A program another test started before the call above can still reset it, so only a wait
        // for this test's own program fails.
        let waited = read.as_ref().is_err_and(|e| {
            matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            )
        });
        assert!(!waited, "{read:?} after {said:?}");
    }

    #[test]
    fn a_reply_ends_when_it_was_served_though_a_copy_of_the_connection_is_still_open() {
        for (max, expected) in [(1, "hello"), (0, "busy")] {
            let copies = Arc::new(Mutex::new(Vec::new()));
            let answer = |text: &'static str| {
                let copies = Arc::clone(&copies);
                move |mut stream: TcpStream| {
                    copies.lock().unwrap().push(stream.try_clone().unwrap());
                    stream.write_all(text.as_bytes()).unwrap();
                }
            };
            let accept = AcceptLoop::start(
                bind_loopback("127.0.0.1:0").unwrap(),
                Arc::default(),
                max,
                answer("busy"),
                answer("hello"),
            )
            .unwrap();
            assert_eq!(whole_reply(&accept).unwrap(), expected);
            assert_eq!(copies.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn only_a_loopback_address_is_bound() {
        let refused = bind_loopback("0.0.0.0:0").unwrap_err().to_string();
        assert!(refused.contains("non-loopback"), "{refused}");
        let unknown = bind_loopback("nowhere").unwrap_err().to_string();
        assert!(unknown.contains("cannot resolve `nowhere`"), "{unknown}");
        let taken = bind_loopback("127.0.0.1:0").unwrap();
        let addr = taken.local_addr().unwrap().to_string();
        let error = bind_loopback(&addr).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
    }
}
