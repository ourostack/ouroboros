//! One-off race: pings aimed at the moment the server's read times out.
#![allow(dead_code)]
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub fn secs() -> u64 {
    std::env::var("RACE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(20)
}

pub fn pair() -> (TcpStream, TcpStream) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    c.set_nodelay(true).unwrap();
    (l.accept().unwrap().0, c)
}

/// How long a read with this timeout really lasts here.
pub fn real(timeout: Duration) -> Duration {
    let (s, _c) = pair();
    s.set_read_timeout(Some(timeout)).unwrap();
    let mut took = vec![];
    for _ in 0..5 {
        let t = Instant::now();
        let e = s.peek(&mut [0]).unwrap_err();
        took.push(t.elapsed());
        eprintln!("timeout {timeout:?} took {:?} ({e:?})", took.last().unwrap());
    }
    took.sort();
    took[2]
}

pub struct Rng(pub u64);
impl Rng {
    pub fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// `real` less 8 ms, plus up to 16 ms.
pub fn aim(real: Duration, rng: &mut Rng) -> Duration {
    (real + Duration::from_micros(rng.below(16_000))).saturating_sub(Duration::from_millis(8))
}

fn open(addr: SocketAddr, path: &str, token: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_nodelay(true).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let auth = if token.is_empty() { String::new() } else { format!("Authorization: Bearer {token}\r\n") };
    write!(s, "GET {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n").unwrap();
    let mut head = vec![];
    while !head.ends_with(b"\r\n\r\n") {
        let mut b = [0];
        s.read_exact(&mut b).unwrap();
        head.push(b[0]);
    }
    assert!(head.starts_with(b"HTTP/1.1 101"), "{}", String::from_utf8_lossy(&head));
    s
}

fn pong(s: &mut TcpStream, n: u32) -> std::io::Result<()> {
    loop {
        let mut h = [0; 2];
        s.read_exact(&mut h)?;
        let len = match h[1] {
            126 => { let mut b = [0; 2]; s.read_exact(&mut b)?; usize::from(u16::from_be_bytes(b)) }
            127 => { let mut b = [0; 8]; s.read_exact(&mut b)?; usize::try_from(u64::from_be_bytes(b)).unwrap() }
            n => usize::from(n),
        };
        let mut body = vec![0; len];
        s.read_exact(&mut body)?;
        if h[0] == 0x8A && body == n.to_be_bytes() { return Ok(()); }
        if h[0] == 0x88 { return Err(std::io::ErrorKind::UnexpectedEof.into()); }
    }
}

/// Every connection pings until time is up; each failure is one lost or closed connection.
pub fn pings(what: &str, servers: &[(SocketAddr, String)], path: &str, timeout: Duration) {
    let real = real(timeout);
    let (tries, bad) = (AtomicU64::new(0), AtomicU64::new(0));
    let end = Instant::now() + Duration::from_secs(secs());
    std::thread::scope(|sc| {
        for (si, (addr, token)) in servers.iter().enumerate() {
            for c in 0..50u64 {
                let (tries, bad) = (&tries, &bad);
                sc.spawn(move || {
                    let mut rng = Rng(0x9E37_79B9 + (si as u64 * 1000 + c + 1) * 7919);
                    let mut s = open(*addr, path, token);
                    let mut n = 0u32;
                    while Instant::now() < end {
                        std::thread::sleep(aim(real, &mut rng));
                        n += 1;
                        tries.fetch_add(1, Ordering::Relaxed);
                        let mut f = vec![0x89, 0x84, 0, 0, 0, 0];
                        f.extend(n.to_be_bytes());
                        if let Err(e) = s.write_all(&f).and_then(|()| pong(&mut s, n)) {
                            bad.fetch_add(1, Ordering::Relaxed);
                            eprintln!("{what}: lost ping {n}: {e:?}");
                            std::thread::sleep(Duration::from_millis(100));
                            s = open(*addr, path, token);
                        }
                    }
                });
            }
        }
    });
    let (tries, bad) = (tries.into_inner(), bad.into_inner());
    eprintln!("RACE {what}: {bad} lost of {tries}");
    assert!(tries > 0 && bad == 0, "{what}: {bad} lost of {tries}");
}
