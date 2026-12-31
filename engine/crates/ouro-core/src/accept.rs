//! The accept loop the loopback HTTP servers share: one thread per connection up to a limit, and
//! a stop that always ends.

#![deny(clippy::disallowed_methods)]

use std::io::{self, Read};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::polled;

/// The pause before trying again when the system refuses a connection, on either side.
const RETRY: Duration = Duration::from_millis(10);

/// How long a refused caller has to finish sending and read why.
/// 10 s: Claude 12-30, #5372, a caller on this machine sends far more than a request in that time; guess,
/// not measured.
const REFUSED_FOR: Duration = Duration::from_secs(10);

/// Ends a connection whose request was refused before all of it was read. Closing it with
/// something unread would reset it, and the caller could lose the refusal (#5372). So this ends our
/// side, then reads and drops what the caller still sends until it closes, for up to 10 seconds.
pub fn finish_refusal(stream: &TcpStream) {
    finish_refusal_within(stream, REFUSED_FOR);
}

fn finish_refusal_within(mut stream: &TcpStream, patience: Duration) {
    let _ = stream.shutdown(Shutdown::Write);
    let until = Instant::now() + patience;
    let mut dropped = [0; 16 * 1024];
    loop {
        let left = until.saturating_duration_since(Instant::now());
        // A timeout of zero is an error, so it ends this too.
        if stream.set_read_timeout(Some(left)).is_err() {
            return;
        }
        // Waits before it reads, because on Windows a read that times out isn't safe.
        match polled::wait(stream).and_then(|_| stream.read(&mut dropped)) {
            Ok(1..) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Ok(0) | Err(_) => return,
        }
    }
}

/// One of a limited number of places, free again when dropped.
struct Place(Arc<AtomicUsize>);

impl Place {
    fn take(taken: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        let place = Self(Arc::clone(taken));
        (taken.fetch_add(1, Ordering::SeqCst) < max).then_some(place)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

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

/// A listener served on its own thread until [`AcceptLoop::stop`].
pub struct AcceptLoop {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl AcceptLoop {
    /// Runs `serve` on a thread of its own for each connection, or `refuse` in place of it while
    /// `max` are being served. Once `stop` is set no further connection is served.
    ///
    /// A refused connection is ended with [`finish_refusal`], up to `max` of them at once. Past
    /// that it is closed right after `refuse`, so that a flood of callers can't pile up threads.
    ///
    /// Share a connection with `Arc::clone`, never `TcpStream::try_clone`: on Windows a program
    /// started meanwhile gets a copy of what `try_clone` makes, and its exit can reset the
    /// connection, which throws away what the client hasn't read yet (#5105). A module that uses
    /// this loop denies `clippy::disallowed_methods`, so that clippy refuses `try_clone` there.
    pub fn start(
        listener: TcpListener,
        stop: Arc<AtomicBool>,
        max: usize,
        refuse: impl Fn(Arc<TcpStream>) + Send + Sync + 'static,
        serve: impl Fn(Arc<TcpStream>) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let addr = listener.local_addr()?;
        let stopped = Arc::clone(&stop);
        let serve = Arc::new(serve);
        let refuse = Arc::new(refuse);
        let serving = Arc::new(AtomicUsize::new(0));
        let refusing = Arc::new(AtomicUsize::new(0));
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(stream) = stream else {
                    std::thread::sleep(RETRY);
                    continue;
                };
                let stream = Arc::new(stream);
                let closing = Arc::clone(&stream);
                if let Some(place) = Place::take(&serving, max) {
                    let serve = Arc::clone(&serve);
                    std::thread::spawn(move || {
                        let _place = place;
                        serve(stream);
                        let _ = closing.shutdown(Shutdown::Write);
                    });
                } else if let Some(place) = Place::take(&refusing, max) {
                    let refuse = Arc::clone(&refuse);
                    std::thread::spawn(move || {
                        let _place = place;
                        refuse(stream);
                        finish_refusal(&closing);
                    });
                } else {
                    refuse(stream);
                    let _ = closing.shutdown(Shutdown::Write);
                }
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

    pub fn is_stopped(&self) -> bool {
        self.thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_none_or(JoinHandle::is_finished)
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
    use std::io::Write;

    fn answering(max: usize) -> AcceptLoop {
        AcceptLoop::start(
            bind_loopback("127.0.0.1:0").unwrap(),
            Arc::default(),
            max,
            |stream| (&*stream).write_all(b"busy").unwrap(),
            |stream| {
                (&*stream).write_all(b"hello").unwrap();
                let _ = (&*stream).read(&mut [0]);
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
        // The first takes the only place for a refusal by staying open. The next is refused without one.
        let mut refused = [connect(), connect()];
        for stream in &mut refused {
            assert_eq!(&greeting(stream), b"busy");
        }
        drop(first);
        while &greeting(&mut connect()) == b"busy" {}
    }

    fn whole_reply(accept: &AcceptLoop) -> io::Result<String> {
        let mut client = TcpStream::connect(accept.local_addr())?;
        client.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut said = String::new();
        client.read_to_string(&mut said).map(|_| said)
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_reply_ends_when_it_was_served_though_a_copy_of_the_connection_is_still_open() {
        for (max, expected) in [(1, "hello"), (0, "busy")] {
            let copies = Arc::new(Mutex::new(Vec::new()));
            let answer = |text: &'static str| {
                let copies = Arc::clone(&copies);
                move |stream: Arc<TcpStream>| {
                    copies.lock().unwrap().push(stream.try_clone().unwrap());
                    (&*stream).write_all(text.as_bytes()).unwrap();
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
    fn a_refused_caller_that_never_stops_sending_is_cut_off() {
        let listener = bind_loopback("127.0.0.1:0").unwrap();
        let mut caller = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let sending = std::thread::spawn(move || while caller.write_all(&[0; 1024]).is_ok() {});
        finish_refusal_within(&stream, Duration::from_millis(200));
        drop(stream);
        sending.join().unwrap();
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
