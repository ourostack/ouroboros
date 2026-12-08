//! stdio transport: a child process speaking newline-delimited JSON-RPC.

use super::transport::Transport;
use crate::error::{McpError, Result};
use crate::util::lock;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};

const STDERR_TAIL_BYTES: usize = 4096;
const MAX_STDIO_LINE_BYTES: u64 = 16 * 1024 * 1024;

pub struct StdioTransport {
    child: Mutex<Option<Child>>,
    stdin: Mutex<Option<ChildStdin>>,
    inbound: Mutex<Option<Receiver<Value>>>,
    stderr_tail: Arc<Mutex<String>>,
}

impl StdioTransport {
    pub fn spawn(
        command: &str,
        args: &[String],
        env: &[(String, String)],
        cwd: Option<&Path>,
    ) -> Result<Self> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| McpError::Transport(format!("cannot start `{command}`: {e}")))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (tx, rx) = channel();
        if let Some(stdout) = stdout {
            std::thread::spawn(move || {
                let mut lines = BufReader::new(stdout);
                let mut buf = String::new();
                loop {
                    buf.clear();
                    let read = (&mut lines)
                        .take(MAX_STDIO_LINE_BYTES.saturating_add(1))
                        .read_line(&mut buf);
                    if !matches!(read, Ok(n) if n > 0) {
                        return;
                    }
                    if (buf.len() as u64) > MAX_STDIO_LINE_BYTES {
                        // Drain remaining bytes of the oversized line in bounded chunks.
                        let mut chunk = [0u8; 4096];
                        loop {
                            match lines.read(&mut chunk) {
                                Ok(0) => return,
                                Ok(n) if chunk[..n].contains(&b'\n') => break,
                                Ok(_) => {}
                                Err(_) => return,
                            }
                        }
                        continue;
                    }
                    // Servers sometimes print banners on stdout; only JSON objects are messages.
                    if let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(buf.trim())
                        && tx.send(v).is_err()
                    {
                        return;
                    }
                }
            });
        }
        let tail = Arc::new(Mutex::new(String::new()));
        if let Some(mut stderr) = stderr {
            let tail = Arc::clone(&tail);
            std::thread::spawn(move || {
                let mut chunk = [0u8; 1024];
                while let Ok(n) = stderr.read(&mut chunk) {
                    if n == 0 {
                        return;
                    }
                    let mut t = lock(&tail);
                    t.push_str(&String::from_utf8_lossy(&chunk[..n]));
                    if t.len() > STDERR_TAIL_BYTES {
                        let mut cut = t.len() - STDERR_TAIL_BYTES;
                        while !t.is_char_boundary(cut) {
                            cut += 1;
                        }
                        t.drain(..cut);
                    }
                }
            });
        }
        Ok(Self {
            child: Mutex::new(Some(child)),
            stdin: Mutex::new(stdin),
            inbound: Mutex::new(Some(rx)),
            stderr_tail: tail,
        })
    }

    /// The last few KiB the server wrote to stderr, for diagnostics.
    pub fn stderr_tail(&self) -> String {
        lock(&self.stderr_tail).clone()
    }
}

impl Transport for StdioTransport {
    fn send(&self, message: &Value) -> Result<()> {
        let mut line = serde_json::to_string(message)
            .map_err(|e| McpError::Protocol(format!("cannot encode message: {e}")))?;
        line.push('\n');
        let mut guard = lock(&self.stdin);
        let stdin = guard.as_mut().ok_or(McpError::Closed)?;
        stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.flush())
            .map_err(|_| McpError::Closed)
    }

    fn take_inbound(&self) -> Option<Receiver<Value>> {
        lock(&self.inbound).take()
    }

    fn close(&self) {
        lock(&self.stdin).take();
        if let Some(mut child) = lock(&self.child).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        self.close();
    }
}

/// How many times a failing server may be restarted before the caller gives up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartBudget {
    pub max_restarts: u32,
    used: u32,
}

impl RestartBudget {
    pub fn new(max_restarts: u32) -> Self {
        Self {
            max_restarts,
            used: 0,
        }
    }

    pub fn used(&self) -> u32 {
        self.used
    }

    /// Spends one restart; false once the budget is exhausted.
    pub fn try_restart(&mut self) -> bool {
        if self.used >= self.max_restarts {
            return false;
        }
        self.used += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_budget_is_bounded() {
        let mut b = RestartBudget::new(2);
        assert!(b.try_restart());
        assert!(b.try_restart());
        assert!(!b.try_restart());
        assert_eq!(b.used(), 2);
    }

    #[test]
    fn missing_command_is_a_transport_error() {
        let err = StdioTransport::spawn("ouro-mcp-definitely-not-a-binary", &[], &[], None)
            .err()
            .unwrap();
        assert!(matches!(err, McpError::Transport(m) if m.contains("cannot start")));
    }
}
