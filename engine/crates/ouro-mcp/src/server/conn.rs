//! Connection loops: stdio and in-memory share one message pump.

use super::{Connection, Delivery, McpServer};
use crate::client::ChannelPeer;
use crate::jsonrpc::{PARSE_ERROR, RpcError, response_err};
use crate::util::lock;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

enum Next {
    Message(Value),
    Invalid,
    End,
}

fn is_request(v: &Value) -> bool {
    v.get("method").is_some() && v.get("id").is_some_and(|id| !id.is_null())
}

/// Pumps messages until `next` ends. Requests run on worker threads so a `notifications/cancelled`
/// that arrives mid-call is read, and honoured, immediately.
fn run_connection(
    server: &Arc<McpServer>,
    mut next: impl FnMut() -> Next,
    send: impl FnMut(&Value) -> bool + Send + 'static,
) {
    let conn = Arc::new(Connection::new());
    let send = Arc::new(Mutex::new(send));
    let (tx, rx) = channel::<Value>();
    let sink = server.add_sink(tx);
    let notify_send = Arc::clone(&send);
    std::thread::spawn(move || {
        while let Ok(m) = rx.recv() {
            lock(&notify_send)(&m);
        }
    });
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    loop {
        match next() {
            Next::End => break,
            Next::Invalid => {
                lock(&send)(&response_err(
                    Value::Null,
                    &RpcError::new(PARSE_ERROR, "parse error"),
                ));
            }
            // `initialize` runs inline so requests pipelined behind it see an initialized session.
            Next::Message(msg)
                if is_request(&msg) && msg.get("method") != Some(&Value::from("initialize")) =>
            {
                if let Some(id) = msg.get("id") {
                    conn.begin(id);
                }
                let (server, conn, send) =
                    (Arc::clone(server), Arc::clone(&conn), Arc::clone(&send));
                workers.retain(|h| !h.is_finished());
                workers.push(std::thread::spawn(move || {
                    let delivery = Delivery::default();
                    if let Some(reply) = server.handle_tracked(&conn, msg, &delivery) {
                        let mut send = lock(&send);
                        if conn.begin_write(&reply) {
                            delivery.write(|| send(&reply));
                        } else {
                            delivery.finish(false);
                        }
                    }
                }));
            }
            Next::Message(msg) => {
                if let Some(reply) = server.handle(&conn, msg) {
                    lock(&send)(&reply);
                }
            }
        }
    }
    conn.cancel_all();
    for w in workers {
        let _ = w.join();
    }
    server.remove_sink(sink);
}

/// Serves newline-delimited JSON-RPC until the reader reaches EOF.
pub fn serve_stdio<R: Read, W: Write + Send + 'static>(
    server: &Arc<McpServer>,
    reader: R,
    mut writer: W,
) -> std::io::Result<()> {
    let send = move |v: &Value| {
        let line = format!("{v}\n");
        writer
            .write_all(line.as_bytes())
            .and_then(|()| writer.flush())
            .is_ok()
    };
    let mut lines = BufReader::new(reader);
    let mut failure = None;
    run_connection(
        server,
        || {
            let mut line = String::new();
            loop {
                line.clear();
                match lines.read_line(&mut line) {
                    Ok(0) => return Next::End,
                    Ok(_) if line.trim().is_empty() => continue,
                    Ok(_) => {
                        return match serde_json::from_str(line.trim()) {
                            Ok(v) => Next::Message(v),
                            Err(_) => Next::Invalid,
                        };
                    }
                    Err(e) => {
                        failure = Some(e);
                        return Next::End;
                    }
                }
            }
        },
        send,
    );
    failure.map_or(Ok(()), Err)
}

/// Serves one in-process client over channels; the thread ends when the client side closes.
pub fn serve_in_memory(server: &Arc<McpServer>, peer: ChannelPeer) -> JoinHandle<()> {
    let server = Arc::clone(server);
    std::thread::spawn(move || {
        let ChannelPeer {
            from_client,
            to_client,
        } = peer;
        run_connection(
            &server,
            || match from_client.recv() {
                Ok(v) => Next::Message(v),
                Err(_) => Next::End,
            },
            move |v| to_client.send(v.clone()).is_ok(),
        );
    })
}
