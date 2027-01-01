//! stdio transport: a child process speaking newline-delimited JSON-RPC.

use super::transport::Transport;
use crate::error::{McpError, Result};
use crate::util::lock;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const STDERR_TAIL_BYTES: usize = 4096;
const MAX_STDIO_LINE_BYTES: u64 = 16 * 1024 * 1024;
/// How long a server gets to exit by itself: after it closes its stdout (so its own exit
/// status is recorded and it is reaped, never left a zombie), and after `close` closes its
/// stdin, the MCP stdio shutdown, before it is killed.
const EXIT_GRACE: Duration = Duration::from_millis(250);
const EXIT_POLL: Duration = Duration::from_millis(5);

pub struct StdioTransport {
    child: Arc<Mutex<Child>>,
    stdin: Mutex<Option<ChildStdin>>,
    inbound: Mutex<Option<Receiver<Value>>>,
    stderr_tail: Arc<Mutex<String>>,
    stderr_done: Arc<AtomicBool>,
    /// `close` killed the process because it did not exit by itself.
    killed: AtomicBool,
    group_stopped: Arc<AtomicBool>,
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
            .env("PATH", ouro_core::exec::tool_path())
            .envs(env.iter().map(|(k, v)| (k, v)));
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        ouro_core::exec::find_program(&mut cmd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        ouro_core::hooks::own_process_group(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| McpError::Transport(format!("cannot start `{command}`: {e}")))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let child = Arc::new(Mutex::new(child));
        let (tx, rx) = channel();
        let group_stopped = Arc::new(AtomicBool::new(false));
        if let Some(stdout) = stdout {
            let child = Arc::clone(&child);
            let group_stopped = Arc::clone(&group_stopped);
            std::thread::spawn(move || {
                pump_stdout(stdout, tx);
                // The server closed its output, which nearly always means it is exiting.
                wait_for_exit(&child, &group_stopped, EXIT_GRACE);
            });
        }
        let tail = Arc::new(Mutex::new(String::new()));
        let stderr_done = Arc::new(AtomicBool::new(stderr.is_none()));
        if let Some(mut stderr) = stderr {
            let tail = Arc::clone(&tail);
            let done = Arc::clone(&stderr_done);
            std::thread::spawn(move || {
                let mut chunk = [0u8; 1024];
                while let Ok(n) = stderr.read(&mut chunk) {
                    if n == 0 {
                        break;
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
                done.store(true, Ordering::SeqCst);
            });
        }
        Ok(Self {
            child,
            stdin: Mutex::new(stdin),
            inbound: Mutex::new(Some(rx)),
            stderr_tail: tail,
            stderr_done,
            killed: AtomicBool::new(false),
            group_stopped,
        })
    }

    /// The last few KiB the server wrote to stderr, for diagnostics.
    pub fn stderr_tail(&self) -> String {
        lock(&self.stderr_tail).clone()
    }

    /// Do not carry startup diagnostics into a later runtime failure.
    pub fn clear_stderr(&self) {
        lock(&self.stderr_tail).clear();
    }

    /// The stderr tail once the stream has ended, waiting up to `grace` for that: a server that
    /// just crashed may still be writing why. Read it after the process has exited.
    pub fn final_stderr_tail(&self, grace: Duration) -> String {
        let deadline = Instant::now() + grace;
        while !self.stderr_done.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(EXIT_POLL);
        }
        self.stderr_tail()
    }

    /// The server process's id. It stays the same after the process exits.
    pub fn pid(&self) -> u32 {
        lock(&self.child).id()
    }

    /// Stops a stalled server and its helpers without waiting for a blocked stdin writer.
    pub fn abort(&self) {
        let mut child = lock(&self.child);
        if self.group_stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        let running = matches!(ouro_core::hooks::peek_child(&mut child), Ok(None));
        if running {
            self.killed.store(true, Ordering::SeqCst);
            ouro_core::hooks::kill_group(child.id());
            let _ = child.kill();
            let _ = child.wait();
        }
        if !running {
            ouro_core::hooks::kill_group(child.id());
            let _ = child.try_wait();
        }
    }

    /// How the server process ended by itself (`exit status: 3`, `signal: 9 (SIGKILL)`), or
    /// `None` while it runs or when `close` had to kill it. Asking reaps an exited process.
    pub fn exit_status(&self) -> Option<ExitStatus> {
        if self.killed.load(Ordering::SeqCst) {
            return None;
        }
        reap_if_ended(&mut lock(&self.child), &self.group_stopped)
            .ok()
            .flatten()
    }
}

/// Forwards each JSON object line from the server until its stdout ends; returning drops
/// `tx`, which tells the client the stream is gone.
fn pump_stdout(stdout: ChildStdout, tx: Sender<Value>) {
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
}

/// Waits up to `grace` for the process to exit, reaping it if it does. True once it has
/// exited (or can no longer be checked); false while it is still running.
fn wait_for_exit(child: &Mutex<Child>, stopped: &AtomicBool, grace: Duration) -> bool {
    let deadline = Instant::now() + grace;
    loop {
        // The lock is held only for each check, so `close` and status reads never queue behind
        // the wait.
        if !matches!(reap_if_ended(&mut lock(child), stopped), Ok(None)) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(EXIT_POLL);
    }
}

fn reap_if_ended(child: &mut Child, stopped: &AtomicBool) -> std::io::Result<Option<ExitStatus>> {
    reap_if_ended_with(child, stopped, ouro_core::hooks::kill_group)
}

fn reap_if_ended_with(
    child: &mut Child,
    stopped: &AtomicBool,
    _stop: impl FnOnce(u32),
) -> std::io::Result<Option<ExitStatus>> {
    if stopped.load(Ordering::SeqCst) {
        return child.try_wait();
    }
    if ouro_core::hooks::peek_child(child)?.is_some() {
        stopped.store(true, Ordering::SeqCst);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        _stop(child.id());
    } else {
        return Ok(None);
    }
    child.try_wait()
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

    /// The server process exited, or `close` stopped it; `None` while it runs.
    fn gone(&self) -> Option<String> {
        if self.killed.load(Ordering::SeqCst) {
            return Some("the server process was stopped".into());
        }
        match reap_if_ended(&mut lock(&self.child), &self.group_stopped) {
            Ok(None) => None,
            Ok(Some(status)) => Some(format!("the server process exited ({status})")),
            Err(e) => Some(format!("the server process cannot be checked: {e}")),
        }
    }

    /// Closes the server's stdin, which asks it to exit, and kills it if it has not exited
    /// within a short grace period. Either way the process is reaped.
    fn close(&self) {
        lock(&self.stdin).take();
        // The RPC timeout can close the transport before the startup supervisor fires.
        // Even a reaped launcher can leave descendants holding its pipes in that race.
        wait_for_exit(&self.child, &self.group_stopped, EXIT_GRACE);
        self.abort();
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

    /// `script` run by the platform's shell.
    fn shell(script: &str) -> (String, Vec<String>) {
        if cfg!(windows) {
            ("cmd".into(), vec!["/C".into(), script.into()])
        } else {
            ("sh".into(), vec!["-c".into(), script.into()])
        }
    }

    fn eventually(what: &str, check: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !check() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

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

    #[test]
    fn a_server_that_exits_by_itself_reports_its_exit_and_its_last_words() {
        let (command, args) = shell("echo going-down 1>&2 && exit 3");
        let transport = StdioTransport::spawn(&command, &args, &[], None).unwrap();
        eventually("the process to exit", || transport.gone().is_some());
        let gone = transport.gone().unwrap();
        assert!(gone.starts_with("the server process exited"), "{gone}");
        assert!(gone.contains('3'), "{gone}");
        assert_eq!(transport.exit_status().and_then(|s| s.code()), Some(3));
        assert!(transport.pid() > 0);
        assert!(
            transport
                .final_stderr_tail(Duration::from_secs(5))
                .contains("going-down")
        );
        // Closing a process that already exited keeps its own exit status.
        transport.close();
        assert_eq!(transport.exit_status().and_then(|s| s.code()), Some(3));
        assert_eq!(
            transport.send(&serde_json::json!({})),
            Err(McpError::Closed)
        );
    }

    #[test]
    fn close_kills_a_server_that_ignores_its_closed_stdin() {
        // Neither waits on stdin, so closing it doesn't end them.
        let (command, args) = if cfg!(windows) {
            shell("ping -n 5 127.0.0.1 >NUL")
        } else {
            shell("exec sleep 5")
        };
        let transport = StdioTransport::spawn(&command, &args, &[], None).unwrap();
        assert_eq!(transport.gone(), None);
        assert_eq!(transport.exit_status(), None);
        transport.close();
        assert_eq!(
            transport.gone().as_deref(),
            Some("the server process was stopped")
        );
        assert_eq!(transport.exit_status(), None);
    }

    #[test]
    fn escaped_workers_reaped_launcher_is_never_signalled_twice() {
        let (command, args) = shell("exit 7");
        let mut child = Command::new(&command).args(&args).spawn().unwrap();
        let stopped = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if reap_if_ended_with(&mut child, &stopped, |_| {})
                .unwrap()
                .is_some()
            {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(EXIT_POLL);
        }
        for _ in 0..3 {
            assert_eq!(
                reap_if_ended_with(&mut child, &stopped, |_| panic!("reopened a reaped PID"))
                    .unwrap()
                    .and_then(|status| status.code()),
                Some(7)
            );
        }
        assert!(stopped.load(Ordering::SeqCst));
        let transport = StdioTransport::spawn(&command, &args, &[], None).unwrap();
        eventually("natural exit before close", || {
            transport.exit_status().is_some()
        });
        transport.close();
        assert_eq!(
            transport.exit_status().and_then(|status| status.code()),
            Some(7)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn escaped_workers_mcp_close() {
        for escaped in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let script = format!(
                r#"alarm 12; my $pid = fork(); defined($pid) or die $!; if (!$pid) {{ {} $SIG{{TERM}} = "IGNORE"; open my $f, ">", "{}" or die $!; print $f "$$\n"; close $f; sleep 12; exit; }} {}"#,
                if escaped {
                    "setpgrp(0, 0) or die $!;"
                } else {
                    ""
                },
                dir.path().join("worker").display(),
                if escaped { "sleep 12;" } else { "exit 0;" },
            );
            let transport =
                StdioTransport::spawn("/usr/bin/perl", &["-e".into(), script], &[], None).unwrap();
            eventually("the disposable worker", || {
                dir.path().join("worker").is_file()
            });
            let pid = std::fs::read_to_string(dir.path().join("worker")).unwrap();
            if !escaped {
                eventually("the disposable launcher's own exit", || {
                    transport.exit_status().is_some()
                });
                assert_eq!(
                    transport.exit_status().and_then(|status| status.code()),
                    Some(0)
                );
            }
            let running = || {
                let output = Command::new("/bin/ps")
                    .args(["-o", "stat=", "-p", pid.trim()])
                    .output()
                    .unwrap();
                let state = String::from_utf8(output.stdout).unwrap();
                !state.trim().is_empty()
            };
            transport.close();
            let deadline = Instant::now() + Duration::from_secs(2);
            while running() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let survivor = running();
            // A failed regression still waits for this exact fixture's twelve-second lifetime.
            eventually("the disposable worker's finite exit", || !running());
            eprintln!(
                "test-owned MCP worker={}, survivor_after_close={survivor}",
                pid.trim()
            );
            assert!(!survivor);
        }
    }
}
