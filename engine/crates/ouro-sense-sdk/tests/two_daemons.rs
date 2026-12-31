//! One sense process and two daemons on one socket path, over real sockets.
use ouro_sense_sdk::transport::{FrameReader, FrameWriter, unix_connector};
use ouro_sense_sdk::*;
use serde_json::{Value, json};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(10);
const SEND: Duration = Duration::from_millis(1500);

/// Stands in for the outside service: each send takes a while, and is kept in order.
#[derive(Default)]
struct Outside {
    began: Mutex<Vec<String>>,
    went: Mutex<Vec<String>>,
    now: AtomicUsize,
    most: AtomicUsize,
}

impl SenseHandler for Outside {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        self.began.lock().unwrap().push(p.idempotency_key.clone());
        std::thread::sleep(SEND);
        self.went.lock().unwrap().push(p.idempotency_key.clone());
        self.now.fetch_sub(1, Ordering::SeqCst);
        Ok(DeliveryReceipt {
            external_message_id: format!("outside-{}", p.idempotency_key),
            delivered_at: 1,
            other_message_ids: vec![],
        })
    }
}

/// A daemon's side of one link: `frames` is everything the sense sent after its handshake.
struct Daemon {
    name: &'static str,
    out: FrameWriter,
    raw: UnixStream,
    frames: Receiver<Frame>,
    seq: u64,
}

impl Daemon {
    fn bind(path: &Path) -> UnixListener {
        let listener = UnixListener::bind(path).unwrap();
        listener.set_nonblocking(true).unwrap();
        listener
    }

    fn accept(name: &'static str, listener: &UnixListener, within: Duration) -> Option<Self> {
        let until = Instant::now() + within;
        let raw = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(_) if Instant::now() > until => return None,
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        raw.set_nonblocking(false).unwrap();
        let mut reader = FrameReader::new(Box::new(raw.try_clone().unwrap()), 1024 * 1024);
        let mut out = FrameWriter::new(Box::new(raw.try_clone().unwrap()));
        assert!(matches!(
            reader.next_frame(),
            Ok(Some(Frame::Request { id: 0, .. }))
        ));
        let hello = json!({"agent_id": "a", "session_nonce": name, "limits": Limits::default()});
        out.send(&Frame::ok(0, &hello)).unwrap();
        let (tx, frames) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(Some(frame)) = reader.next_frame() {
                let beat = matches!(&frame, Frame::Notification { .. });
                if !beat && tx.send(frame).is_err() {
                    return;
                }
            }
        });
        Some(Self {
            name,
            out,
            raw,
            frames,
            seq: 0,
        })
    }

    fn stamp(&mut self, mut params: Value) -> Value {
        self.seq += 1;
        params["nonce"] = json!(self.name);
        params["seq"] = json!(self.seq);
        params
    }

    fn send(&mut self, id: u64, key: &str) {
        let params = self.stamp(json!({"idempotency_key": key, "transport": "voice",
            "conversation_id": "c", "kind": "message", "text": key}));
        self.out
            .send(&Frame::request(id, method::OUTBOUND, &params))
            .unwrap();
    }

    fn hands_over(&mut self) {
        let params = self.stamp(json!({}));
        self.out
            .send(&Frame::notification("sense.handed_over", &params))
            .unwrap();
    }

    /// The receipt for send `id`, if it comes.
    fn receipt(&self, id: u64) -> Option<String> {
        match self.frames.recv_timeout(T) {
            Ok(Frame::Response {
                id: got,
                outcome: Ok(v),
            }) if got == id => Some(v["external_message_id"].as_str().unwrap().into()),
            _ => None,
        }
    }

    /// Saves the next message the sense brings and says so.
    fn takes_message(&mut self) -> Option<String> {
        let Ok(Frame::Request { id, method, params }) = self.frames.recv_timeout(T) else {
            return None;
        };
        assert_eq!(method, method::INBOUND);
        let ack = json!({"accepted": true, "duplicate": false});
        self.out.send(&Frame::ok(id, &ack)).unwrap();
        Some(params["idempotency_key"].as_str().unwrap().into())
    }
}

fn sense(path: &Path) -> (Arc<SenseClient>, Arc<Outside>) {
    let outside = Arc::new(Outside::default());
    let client = SenseClient::start(
        ClientConfig::new("voice", "t", Capabilities::default()),
        Arc::new(unix_connector(path.into())),
        outside.clone(),
        Arc::new(NullSink),
    );
    (Arc::new(client), outside)
}

fn message(key: &str) -> InboundParams {
    InboundParams {
        idempotency_key: key.into(),
        transport: "voice".into(),
        conversation_id: "c".into(),
        thread_id: None,
        sender_external_id: "someone".into(),
        sent_at: 1,
        content_blocks: vec![ContentBlock::Text { text: "hi".into() }],
        attachments: vec![],
        transport_meta: json!({}),
    }
}

fn until(what: &str, holds: impl Fn() -> bool) {
    let give_up = Instant::now() + T;
    while !holds() {
        assert!(Instant::now() < give_up, "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// How it is today, and stays for a daemon that says nothing: one link at a time.
#[test]
fn without_a_hand_over_the_next_daemon_waits_and_the_send_loses_its_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s");
    let first = Daemon::bind(&path);
    let (client, outside) = sense(&path);
    let mut old = Daemon::accept("old", &first, T).unwrap();
    drop(first);
    std::fs::remove_file(&path).unwrap();
    let second = Daemon::bind(&path);
    assert!(
        Daemon::accept("new", &second, Duration::from_secs(1)).is_none(),
        "the sense keeps to its one link while the old daemon holds it"
    );
    old.send(1, "in-progress");
    until("the send began", || {
        outside.began.lock().unwrap().len() == 1
    });
    let let_go = Instant::now();
    old.raw.shutdown(std::net::Shutdown::Both).unwrap();
    let new = Daemon::accept("new", &second, T).unwrap();
    println!(
        "TODAY new daemon connected {} ms after the old let go; the send takes {} ms",
        let_go.elapsed().as_millis(),
        SEND.as_millis()
    );
    assert_eq!(
        *outside.went.lock().unwrap(),
        ["in-progress"],
        "it went out"
    );
    assert_eq!(
        old.receipt(1),
        None,
        "and the daemon that sent it never hears"
    );
    assert!(new.frames.try_recv().is_err(), "nor does the new one");
    client.shutdown();
}

/// With the hand-over: both at once, each with its own receipts, and new messages only to the new.
#[test]
fn one_sense_serves_the_old_daemon_and_the_new_one_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s");
    let first = Daemon::bind(&path);
    let (client, outside) = sense(&path);
    let mut old = Daemon::accept("old", &first, T).unwrap();
    old.send(1, "in-progress");
    until("the send began", || {
        outside.began.lock().unwrap().len() == 1
    });
    drop(first);
    std::fs::remove_file(&path).unwrap();
    // Before the hand-over a message still has somewhere to go.
    let to_old = {
        let client = Arc::clone(&client);
        std::thread::spawn(move || client.send_inbound(&message("before")))
    };
    assert_eq!(old.takes_message().as_deref(), Some("before"));
    assert!(to_old.join().unwrap().unwrap().accepted);
    let second = Daemon::bind(&path);
    let asked = Instant::now();
    old.hands_over();
    let mut new = Daemon::accept("new", &second, T).unwrap();
    assert!(
        outside.went.lock().unwrap().is_empty(),
        "the new daemon is in while the old one's send still runs"
    );
    println!(
        "SWAP new daemon connected after {} ms",
        asked.elapsed().as_millis()
    );
    until("new messages go to the new daemon", || {
        client.handshake().is_some_and(|h| h.session_nonce == "new")
    });
    // The same request id from both: an answer goes back on the link that asked.
    new.send(1, "from-new");
    old.send(2, "old-again");
    let to_new = {
        let client = Arc::clone(&client);
        std::thread::spawn(move || client.send_inbound(&message("after")))
    };
    assert_eq!(new.takes_message().as_deref(), Some("after"));
    assert!(to_new.join().unwrap().unwrap().accepted);
    assert_eq!(old.receipt(1).as_deref(), Some("outside-in-progress"));
    assert_eq!(new.receipt(1).as_deref(), Some("outside-from-new"));
    assert_eq!(old.receipt(2).as_deref(), Some("outside-old-again"));
    assert_eq!(outside.most.load(Ordering::SeqCst), 1, "one send at a time");
    // The old daemon exits: the new one's link and new messages carry on.
    old.raw.shutdown(std::net::Shutdown::Both).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(Daemon::accept("extra", &second, Duration::from_millis(700)).is_none());
    new.send(2, "last");
    assert_eq!(new.receipt(2).as_deref(), Some("outside-last"));
    assert_eq!(
        *outside.went.lock().unwrap(),
        outside.began.lock().unwrap().clone()
    );
    assert_eq!(outside.went.lock().unwrap().len(), 4, "each went once");
    client.shutdown();
}
