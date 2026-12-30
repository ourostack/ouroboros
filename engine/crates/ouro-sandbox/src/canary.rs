//! Canary processes: tiny scripts run under a real profile to prove, on this host, that reads
//! outside the allowlist, writes outside the allowlist and network connections really fail.

use crate::exec::{self, Launch};
use crate::probe::CanaryResult;
use crate::spec::{CommandSpec, NetworkScope, SandboxError, SandboxSpec};
use ouro_core::{CancelToken, OsRng, random_hex};
use std::net::TcpListener;
use std::path::{Path, PathBuf};

pub type Prepare<'a> = &'a dyn Fn(&SandboxSpec, &CommandSpec) -> Result<Launch, SandboxError>;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_script(
    prepare: Prepare<'_>,
    spec: &SandboxSpec,
    shell: &str,
    script: &str,
    cwd: &Path,
) -> Option<(String, String)> {
    let cmd = CommandSpec::new(shell, &["-c", script], cwd);
    let launch = prepare(spec, &cmd).ok()?;
    let out = exec::run(
        launch,
        false,
        &spec.limits,
        &CancelToken::new(),
        None,
        &|_, _| {},
    )
    .ok()?;
    Some((out.stdout, out.stderr))
}

fn sh_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// Runs the filesystem canary, and optionally the network ones. `with_loopback` also checks
/// that a loopback connection succeeds under a loopback-only profile.
pub fn run_canary(prepare: Prepare<'_>, with_loopback: bool) -> CanaryResult {
    let mut result = CanaryResult::default();
    let root = std::env::temp_dir().join(format!("ouro-canary-{}", random_hex(&OsRng, 8)));
    let allowed = root.join("allowed");
    let forbidden = root.join("forbidden");
    let secret = root.join("secret.txt");
    let setup = std::fs::create_dir_all(&allowed)
        .and_then(|_| std::fs::create_dir_all(&forbidden))
        .and_then(|_| std::fs::write(&secret, "canary-secret"));
    let scratch = Scratch(root);
    if let Err(e) = setup {
        result.detail = format!("canary scratch directory failed: {e}");
        return result;
    }
    let (allowed, forbidden, secret) = match (
        allowed.canonicalize(),
        forbidden.canonicalize(),
        secret.canonicalize(),
    ) {
        (Ok(a), Ok(f), Ok(s)) => (a, f, s),
        _ => {
            result.detail = "canary scratch paths did not resolve".into();
            return result;
        }
    };
    let spec = SandboxSpec::locked_down("canary")
        .writes(allowed.clone())
        .timeout_ms(15_000);
    let script = format!(
        "echo ok > {a}/w 2>/dev/null && echo WRITE_OK\n\
         cat {s} >/dev/null 2>&1 && echo READ_LEAK\n\
         echo x > {f}/w 2>/dev/null && echo WRITE_LEAK\n\
         echo DONE",
        a = sh_quote(&allowed),
        s = sh_quote(&secret),
        f = sh_quote(&forbidden),
    );
    match run_script(prepare, &spec, "/bin/sh", &script, &allowed) {
        Some((stdout, stderr)) => {
            let has = |t: &str| stdout.lines().any(|l| l == t);
            result.allowed_write_works = has("WRITE_OK");
            result.read_denied = has("DONE") && !has("READ_LEAK");
            result.write_denied = has("DONE") && !has("WRITE_LEAK");
            if !has("DONE") {
                result.detail = format!("canary did not finish: {}", stderr.trim());
            }
        }
        None => {
            result.detail = "canary could not be started under the profile".into();
            return result;
        }
    }
    if !result.allowed_write_works || !Path::new("/bin/bash").exists() {
        return result;
    }
    result.network_denied = probe_connect(prepare, &spec, &allowed).map(|reached| !reached);
    if with_loopback {
        let loopback = spec.clone().network(NetworkScope::Loopback);
        result.loopback_allowed = probe_connect(prepare, &loopback, &allowed);
    }
    drop(scratch);
    result
}

/// Whether bash inside the sandbox could open a TCP connection to a loopback listener held by
/// this process. `None` when bash did not run at all.
fn probe_connect(prepare: Prepare<'_>, spec: &SandboxSpec, cwd: &Path) -> Option<bool> {
    let listener = TcpListener::bind("127.0.0.1:0").ok()?;
    let port = listener.local_addr().ok()?.port();
    let script = format!(
        "echo BASH_RAN\n(exec 3<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null && echo CONNECTED\necho DONE"
    );
    let (stdout, _) = run_script(prepare, spec, "/bin/bash", &script, cwd)?;
    let ran = stdout.lines().any(|l| l == "BASH_RAN") && stdout.lines().any(|l| l == "DONE");
    ran.then(|| stdout.lines().any(|l| l == "CONNECTED"))
}
