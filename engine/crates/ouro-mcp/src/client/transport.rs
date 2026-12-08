//! The transport seam: the client writes messages and reads whatever the server sends back.

use crate::error::{McpError, Result};
use crate::util::lock;
use serde_json::Value;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};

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
    fn close(&self);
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
}
