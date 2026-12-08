//! Process identity helpers: liveness, a start-time token that survives pid reuse, and
//! process-group termination.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcInfo {
    /// Stable for the life of the process; differs for a later process that reuses the pid.
    pub start_token: u64,
    pub zombie: bool,
}

fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(target_os = "linux")]
pub fn inspect(pid: u32) -> Option<ProcInfo> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_linux_stat(&stat)
}

#[cfg(all(unix, not(target_os = "linux")))]
pub fn inspect(pid: u32) -> Option<ProcInfo> {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=,lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    parse_ps(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(windows)]
pub fn inspect(pid: u32) -> Option<ProcInfo> {
    let out = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.contains(&format!("\"{pid}\"")).then_some(ProcInfo {
        start_token: 0,
        zombie: false,
    })
}

/// `/proc/<pid>/stat`: the command name sits in parentheses and may itself contain spaces or
/// parentheses, so fields are counted from the last `)`.
pub fn parse_linux_stat(stat: &str) -> Option<ProcInfo> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let state = fields.first()?;
    let start: u64 = fields.get(19)?.parse().ok()?;
    Some(ProcInfo {
        start_token: start,
        zombie: *state == "Z",
    })
}

pub fn parse_ps(output: &str) -> Option<ProcInfo> {
    let line = output.lines().find(|l| !l.trim().is_empty())?;
    let mut parts = line.split_whitespace();
    let stat = parts.next()?;
    let started = parts.collect::<Vec<_>>().join(" ");
    if started.is_empty() {
        return None;
    }
    Some(ProcInfo {
        start_token: fnv(&started),
        zombie: stat.starts_with('Z'),
    })
}

pub fn is_alive(pid: u32) -> bool {
    inspect(pid).is_some_and(|p| !p.zombie)
}

#[cfg(unix)]
pub fn kill_group(pid: u32) {
    let Ok(pid) = i32::try_from(pid) else { return };
    if pid <= 1 {
        return;
    }
    // SAFETY: `kill` takes plain integers and no pointers; a negative pid signals the process
    // group, and pid <= 1 is excluded above so this can never signal every process.
    #[allow(unsafe_code)]
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
        libc::kill(pid, libc::SIGKILL);
    }
}

#[cfg(windows)]
pub fn kill_group(pid: u32) {
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}
