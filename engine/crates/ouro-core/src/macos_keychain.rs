//! A macOS keychain save must not open the reset dialog or wait for someone to dismiss it.

use std::io::{self, ErrorKind, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// Same budget as the vault's TOOL_WAIT (Ari's agents, 2026-12-23): a local operation
/// normally answers in under a second. The probe and write share it.
pub const SAVE_WAIT: Duration = Duration::from_secs(30);
pub const NO_DEFAULT: &str = "this macOS account has no default keychain";
pub const CHOOSE_DEFAULT: &str =
    "Choose an existing default keychain in Keychain Access, then retry the save";
pub const UNCONFIRMED: &str = "macOS didn't confirm a usable default keychain";
pub const CHECK_FAILED: &str = "macOS default keychain check failed: ";
pub const TIMED_OUT: &str = "macOS Keychain didn't respond";

/// A tool's exit code (absent if signalled) and output. A keychain read prints its
/// value on stdout, so it is wiped on drop.
pub struct Reply {
    pub code: Option<i32>,
    pub stdout: Zeroizing<Vec<u8>>,
    pub stderr: Vec<u8>,
}

pub enum SaveError {
    NoDefault,
    Unconfirmed,
    Probe(Reply),
    ProbeTool(io::Error),
    Tool(io::Error),
}

/// Only a positive answer authorizes an add. An exit of 1 alone could be a refusal.
pub fn save(
    line: &[u8],
    wait: Duration,
    mut invoke: impl FnMut(&[&str], Option<&[u8]>, Instant) -> io::Result<Reply>,
) -> Result<Reply, SaveError> {
    let deadline = Instant::now() + wait;
    let probe = invoke(&["default-keychain"], None, deadline).map_err(SaveError::ProbeTool)?;
    let detail = String::from_utf8_lossy(&probe.stderr);
    let diagnostic = detail.trim();
    let diagnostic = diagnostic.strip_suffix('.').unwrap_or(diagnostic);
    if probe.code == Some(1)
        && probe.stdout.trim_ascii().is_empty()
        && matches!(
            diagnostic,
            "A default keychain could not be found"
                | "security: SecKeychainCopyDefault: A default keychain could not be found"
                | "security: SecKeychainCopyDomainDefault user: A default keychain could not be found"
        )
    {
        return Err(SaveError::NoDefault);
    }
    if probe.code != Some(0) {
        return Err(SaveError::Probe(probe));
    }
    let path = probe.stdout.trim_ascii();
    let path = path
        .strip_prefix(b"\"")
        .and_then(|s| s.strip_suffix(b"\""))
        .unwrap_or(path);
    if !detail.trim().is_empty()
        || !path.starts_with(b"/")
        || path.ends_with(b"/")
        || path.iter().any(|b| b.is_ascii_control() || *b == b'"')
    {
        return Err(SaveError::Unconfirmed);
    }
    if Instant::now() >= deadline {
        return Err(SaveError::ProbeTool(ErrorKind::TimedOut.into()));
    }
    invoke(&["-i"], Some(line), deadline).map_err(SaveError::Tool)
}

pub fn save_with_command(
    security: impl Fn() -> Command,
    line: &[u8],
    wait: Duration,
) -> Result<Reply, SaveError> {
    save(line, wait, |args, input, end| {
        let mut tool = security();
        tool.args(args);
        run(tool, input, end)
    })
}

/// Keep the child handle on the waiting thread. A stalled input pipe must not prevent
/// killing the child, and a failed write must not turn a zero exit into a successful save.
pub fn run(mut cmd: Command, input: Option<&[u8]>, deadline: Instant) -> io::Result<Reply> {
    if Instant::now() >= deadline {
        return Err(ErrorKind::TimedOut.into());
    }
    crate::hooks::own_process_group(&mut cmd);
    let mut child = cmd
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let result = communicate(&mut child, input, deadline);
    if result.is_err() {
        // The group leader is still unreaped here: its PID cannot have been recycled.
        // Stop just the group created above, including children holding inherited pipes.
        #[cfg(unix)]
        crate::hooks::kill_group(child.id());
        let killed = child.kill();
        // Match the one-second reap allowance in ouro_cli::output_fed_until. A kernel
        // that cannot stop the child promptly must not block the caller's thread.
        let until = Instant::now() + Duration::from_secs(1);
        while child.try_wait()?.is_none() {
            if Instant::now() >= until {
                std::thread::Builder::new().spawn(move || child.wait())?;
                return Err(io::Error::other(
                    "couldn't confirm the keychain tool exited",
                ));
            }
            pause(until);
        }
        killed?;
    }
    let (reply, written) = result?;
    if reply.code == Some(0) {
        written?;
    }
    Ok(reply)
}

fn pipe<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<Receiver<io::Result<T>>> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new().spawn(move || {
        let _ = tx.send(work());
    })?;
    Ok(rx)
}

fn receive<T>(rx: Receiver<io::Result<T>>, deadline: Instant) -> io::Result<T> {
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|error| match error {
            RecvTimeoutError::Timeout => ErrorKind::TimedOut,
            RecvTimeoutError::Disconnected => ErrorKind::BrokenPipe,
        })?
}

fn read(mut stream: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn pause(deadline: Instant) {
    // Match ouro_cli::output_fed_until's wait granularity.
    std::thread::sleep(
        Duration::from_millis(5).min(deadline.saturating_duration_since(Instant::now())),
    );
}

fn communicate(
    child: &mut Child,
    input: Option<&[u8]>,
    deadline: Instant,
) -> io::Result<(Reply, io::Result<()>)> {
    let stdout = child.stdout.take().ok_or(ErrorKind::BrokenPipe)?;
    let stderr = child.stderr.take().ok_or(ErrorKind::BrokenPipe)?;
    let out = pipe(move || read(stdout))?;
    let err = pipe(move || read(stderr))?;
    let written = if let Some(input) = input {
        let mut stdin = child.stdin.take().ok_or(ErrorKind::BrokenPipe)?;
        let bytes = Zeroizing::new(input.to_vec());
        let writer = pipe(move || stdin.write_all(&bytes))?;
        receive(writer, deadline)
    } else {
        Ok(())
    };
    // Do not reap the leader while a descendant can still have one of the pipes open.
    let stdout = Zeroizing::new(receive(out, deadline)?);
    let stderr = receive(err, deadline)?;
    let status = loop {
        if Instant::now() >= deadline {
            return Err(ErrorKind::TimedOut.into());
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        pause(deadline);
    };
    // A tool that refused the add can close stdin early. Keep its status when available.
    Ok((
        Reply {
            code: status.code(),
            stdout,
            stderr,
        },
        written,
    ))
}
