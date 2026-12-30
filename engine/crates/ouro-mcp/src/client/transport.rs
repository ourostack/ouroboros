//! The transport seam: the client writes messages and reads whatever the server sends back.

use crate::error::{McpError, Result};
use crate::util::lock;
use serde_json::Value;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

pub trait Transport: Send + Sync {
    /// Delivers one JSON-RPC message. Responses and server-initiated messages arrive on the
    /// inbound channel, never as a return value.
    fn send(&self, message: &Value) -> Result<()>;
    /// The inbound stream; handed out once. It disconnects when the transport is gone.
    fn take_inbound(&self) -> Option<Receiver<Value>>;
    fn set_protocol_version(&self, _version: &str) {}
    /// Forget any server-side session so the next `initialize` starts fresh.
    fn reset_session(&self) {}
    /// Called after the handshake; HTTP opens its server-initiated message stream here.
    fn start_listener(&self) {}
    /// Whether the server has said that it forgot the session.
    fn session_ended(&self) -> bool {
        false
    }
    /// How often the server may have changed something while nobody heard of it: once each time its
    /// message stream opens, or turns out not to be offered after all.
    fn unheard(&self) -> u64 {
        0
    }
    /// Whether the server offers a message stream, or may offer one, that is not open now, so an
    /// announcement would not be heard.
    fn deaf(&self) -> bool {
        false
    }
    /// Why the server can no longer be reached, or `None` while it may still be. A stdio
    /// server says its process exited, and how; asking reaps the process.
    fn gone(&self) -> Option<String> {
        None
    }
    fn close(&self);
}

/// A transport its maker shares with the [`Client`](super::Client), so the maker can still
/// read it afterwards: a stdio server's process id, exit status and stderr.
impl<T: Transport + ?Sized> Transport for Arc<T> {
    fn send(&self, message: &Value) -> Result<()> {
        (**self).send(message)
    }

    fn take_inbound(&self) -> Option<Receiver<Value>> {
        (**self).take_inbound()
    }

    fn set_protocol_version(&self, version: &str) {
        (**self).set_protocol_version(version);
    }

    fn reset_session(&self) {
        (**self).reset_session();
    }

    fn start_listener(&self) {
        (**self).start_listener();
    }

    fn session_ended(&self) -> bool {
        (**self).session_ended()
    }

    fn unheard(&self) -> u64 {
        (**self).unheard()
    }

    fn deaf(&self) -> bool {
        (**self).deaf()
    }

    fn gone(&self) -> Option<String> {
        (**self).gone()
    }

    fn close(&self) {
        (**self).close();
    }
}

/// In-memory duplex transport, paired with a [`ChannelPeer`] that plays the server.
pub struct ChannelTransport {
    outbound: Mutex<Option<Sender<Value>>>,
    inbound: Mutex<Option<Receiver<Value>>>,
}

pub struct ChannelPeer {
    pub from_client: Receiver<Value>,
    pub to_client: Sender<Value>,
}

impl ChannelTransport {
    pub fn pair() -> (ChannelTransport, ChannelPeer) {
        let (out_tx, out_rx) = channel();
        let (in_tx, in_rx) = channel();
        (
            ChannelTransport {
                outbound: Mutex::new(Some(out_tx)),
                inbound: Mutex::new(Some(in_rx)),
            },
            ChannelPeer {
                from_client: out_rx,
                to_client: in_tx,
            },
        )
    }
}

impl Transport for ChannelTransport {
    fn send(&self, message: &Value) -> Result<()> {
        match lock(&self.outbound).as_ref() {
            Some(tx) => tx.send(message.clone()).map_err(|_| McpError::Closed),
            None => Err(McpError::Closed),
        }
    }

    fn take_inbound(&self) -> Option<Receiver<Value>> {
        lock(&self.inbound).take()
    }

    fn close(&self) {
        lock(&self.outbound).take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn channel_pair_moves_messages_both_ways_and_closes() {
        let (t, peer) = ChannelTransport::pair();
        t.send(&json!({"a": 1})).unwrap();
        assert_eq!(peer.from_client.recv().unwrap(), json!({"a": 1}));
        peer.to_client.send(json!({"b": 2})).unwrap();
        let rx = t.take_inbound().unwrap();
        assert!(t.take_inbound().is_none());
        assert_eq!(rx.recv().unwrap(), json!({"b": 2}));
        t.close();
        assert_eq!(t.send(&json!(1)), Err(McpError::Closed));
        assert!(peer.from_client.recv().is_err());
    }

    #[test]
    fn a_shared_transport_is_still_the_same_transport() {
        let (t, peer) = ChannelTransport::pair();
        let shared = Arc::new(t);
        let handle: Box<dyn Transport> = Box::new(Arc::clone(&shared));
        handle.set_protocol_version("2025-11-25");
        handle.reset_session();
        handle.start_listener();
        assert_eq!(handle.gone(), None);
        handle.send(&json!({"a": 1})).unwrap();
        assert_eq!(peer.from_client.recv().unwrap(), json!({"a": 1}));
        assert!(handle.take_inbound().is_some());
        assert!(shared.take_inbound().is_none());
        handle.close();
        assert_eq!(shared.send(&json!(1)), Err(McpError::Closed));
    }
}
