#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod ahp_roundtrip;
mod continuity;
mod first_class_ahp;
mod prompt_fidelity;
mod steering_ack;

#[cfg(target_os = "linux")]
#[path = "../../../test-support/paused_process.rs"]
mod paused_process;

/// The next message. A signal that arrives while this thread waits ends the read with
/// `Interrupted`, which doesn't close the connection, so it reads again, as the sense does.
fn next_message(
    ws: &mut tungstenite::WebSocket<std::net::TcpStream>,
) -> tungstenite::Result<tungstenite::Message> {
    loop {
        match ws.read() {
            Err(tungstenite::Error::Io(e)) if e.kind() == std::io::ErrorKind::Interrupted => {}
            read => return read,
        }
    }
}
