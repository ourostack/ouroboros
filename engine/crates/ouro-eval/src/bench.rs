//! Controlled-runner resource budget verifier (`ouro-eval bench`, RFC 0001 §7).
//!
//! Measures:
//! 1. Idle daemon RSS (`Daemon` + `ArcStore` + `ouro-sense-host::Host` + 3 connected mock
//!    senses + 1 synthetic `.ouro` bundle) via `/proc/<pid>/status` `VmRSS` on Linux,
//!    `ps -o rss= -p <pid>` on macOS, and PowerShell `WorkingSet64` on Windows.
//!    Target: `<= 35.0 MB`.
//! 2. Cold startup latency (ms) across repeated cold child invocations (`min`, `p50`, `p95`,
//!    `max`, and `noise_band_ms`). Target: `<= 150.0 ms` p95 for daemon cold boot.

use crate::fixtures::{FixtureOptions, create_synthetic_bundle};
use ouro_arc::ArcStore;
use ouro_core::exec::{CancelToken, SystemClock, Trust};
use ouro_core::telemetry::NullSink;
use ouro_daemon::Daemon;
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::{ExternalId, FriendRecord, StaticFriends};
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::runner::{ApprovalDecision, TurnReply, TurnRequest, TurnRunner};
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, OutboundParams, ReconnectPolicy, RpcError,
    SenseClient, SenseHandler,
};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const DEFAULT_TARGET_RSS_MB: f64 = 35.0;
pub const DEFAULT_TARGET_STARTUP_P95_MS: f64 = 150.0;

#[derive(Debug, Clone, Copy)]
pub struct BenchConfig {
    pub iterations: usize,
    pub settle_ms: u64,
    pub senses: usize,
    pub target_rss_mb: f64,
    pub target_startup_p95_ms: f64,
}

impl Default for BenchConfig {
    fn default() -> Self {
        Self {
            iterations: 7,
            settle_ms: 500,
            senses: 3,
            target_rss_mb: DEFAULT_TARGET_RSS_MB,
            target_startup_p95_ms: DEFAULT_TARGET_STARTUP_P95_MS,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdleDaemonMetrics {
    pub senses_connected: usize,
    pub settle_ms: u64,
    pub rss_bytes: u64,
    pub rss_mb: f64,
    pub target_rss_mb: f64,
    pub within_budget: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColdStartupMetrics {
    pub iterations: usize,
    pub samples_ms: Vec<f64>,
    pub min_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub noise_band_ms: f64,
    pub target_p95_ms: f64,
    pub within_budget: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BudgetReport {
    pub schema: String,
    pub os: String,
    pub arch: String,
    pub build_profile: String,
    pub idle_daemon: IdleDaemonMetrics,
    pub cold_startup: ColdStartupMetrics,
    pub all_within_budget: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum BenchError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to measure process RSS for pid {pid}: {detail}")]
    RssUnavailable { pid: u32, detail: String },
    #[error("bench helper exited unexpectedly: {0}")]
    HelperFailed(String),
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).ceil() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Parses `VmRSS:` (in kB) from Linux `/proc/<pid>/status` content.
pub fn parse_linux_vm_rss_bytes(status: &str) -> Option<u64> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb.saturating_mul(1024));
        }
    }
    None
}

/// Reads real OS Resident Set Size (bytes) for `pid` without `unsafe`.
pub fn read_process_rss_bytes(pid: u32) -> Result<u64, BenchError> {
    #[cfg(target_os = "linux")]
    {
        let path = format!("/proc/{pid}/status");
        let text = std::fs::read_to_string(&path).map_err(|e| BenchError::RssUnavailable {
            pid,
            detail: e.to_string(),
        })?;
        parse_linux_vm_rss_bytes(&text).ok_or_else(|| BenchError::RssUnavailable {
            pid,
            detail: "VmRSS field missing in /proc/<pid>/status".into(),
        })
    }
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()?;
        if !out.status.success() {
            return Err(BenchError::RssUnavailable {
                pid,
                detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        let kb: u64 = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .map_err(|e: std::num::ParseIntError| BenchError::RssUnavailable {
                pid,
                detail: e.to_string(),
            })?;
        Ok(kb.saturating_mul(1024))
    }
    #[cfg(target_os = "windows")]
    {
        let out = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!("(Get-Process -Id {pid}).WorkingSet64"),
            ])
            .output()?;
        if !out.status.success() {
            return Err(BenchError::RssUnavailable {
                pid,
                detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u64>()
            .map_err(|e| BenchError::RssUnavailable {
                pid,
                detail: e.to_string(),
            })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Err(BenchError::RssUnavailable {
            pid,
            detail: "unsupported target OS".into(),
        })
    }
}

/// Runs the controlled-runner budget benchmark by spawning `exe` in `--probe-boot` and
/// `--idle-daemon` helper modes against a fresh synthetic `.ouro` bundle.
pub fn run_budget_bench(exe: &Path, cfg: &BenchConfig) -> Result<BudgetReport, BenchError> {
    let dir = tempfile::tempdir()?;
    let bundle = create_synthetic_bundle(dir.path(), "bench-synth", &FixtureOptions::default())?;

    // 1. Cold startup measurements across `cfg.iterations` fresh OS child spawns.
    let mut samples_ms = Vec::with_capacity(cfg.iterations.max(1));
    for _ in 0..cfg.iterations.max(1) {
        let start = Instant::now();
        let out = Command::new(exe)
            .args(["--probe-boot", "--bundle", &bundle.to_string_lossy()])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()?;
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        if !out.status.success() {
            return Err(BenchError::HelperFailed(format!(
                "--probe-boot failed (exit {:?}): {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            )));
        }
        samples_ms.push(round2(elapsed_ms));
    }
    let mut sorted = samples_ms.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let min_ms = sorted.first().copied().unwrap_or(0.0);
    let max_ms = sorted.last().copied().unwrap_or(0.0);
    let p50_ms = percentile(&sorted, 0.50);
    let p95_ms = percentile(&sorted, 0.95);
    let noise_band_ms = round2((max_ms - min_ms).max(0.0));
    let startup_ok = p95_ms <= cfg.target_startup_p95_ms;

    // 2. Idle daemon RSS measurement with `cfg.senses` connected mock senses.
    let mut child = Command::new(exe)
        .args([
            "--idle-daemon",
            "--bundle",
            &bundle.to_string_lossy(),
            "--senses",
            &cfg.senses.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let child_pid = child.id();
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(BenchError::HelperFailed(
            "failed to capture --idle-daemon stdout".into(),
        ));
    };
    let mut reader = BufReader::new(stdout);
    let mut ready_line = String::new();
    let n = reader.read_line(&mut ready_line)?;
    if n == 0 || !ready_line.trim().starts_with("READY") {
        let _ = child.kill();
        let _ = child.wait();
        return Err(BenchError::HelperFailed(format!(
            "idle daemon did not signal READY (got `{}`)",
            ready_line.trim()
        )));
    }

    if cfg.settle_ms > 0 {
        std::thread::sleep(Duration::from_millis(cfg.settle_ms));
    }
    let rss_bytes = read_process_rss_bytes(child_pid);

    // Ask the idle daemon child to shut down cleanly via stdin EOF.
    drop(child.stdin.take());
    let _ = child.wait();

    let rss_bytes = rss_bytes?;
    let rss_mb = round2(rss_bytes as f64 / (1024.0 * 1024.0));
    let rss_ok = rss_mb <= cfg.target_rss_mb;

    let build_profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };

    Ok(BudgetReport {
        schema: "ouro.eval.budget.v1".into(),
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        build_profile: build_profile.into(),
        idle_daemon: IdleDaemonMetrics {
            senses_connected: cfg.senses,
            settle_ms: cfg.settle_ms,
            rss_bytes,
            rss_mb,
            target_rss_mb: cfg.target_rss_mb,
            within_budget: rss_ok,
        },
        cold_startup: ColdStartupMetrics {
            iterations: samples_ms.len(),
            samples_ms,
            min_ms,
            p50_ms,
            p95_ms,
            max_ms,
            noise_band_ms,
            target_p95_ms: cfg.target_startup_p95_ms,
            within_budget: startup_ok,
        },
        all_within_budget: rss_ok && startup_ok,
    })
}

/// Helper mode `--probe-boot`: cold-boots `Daemon` on `bundle` and verifies `status` + `doctor`.
pub fn run_probe_boot(bundle: &Path) -> Result<(), String> {
    let daemon = Daemon::open(bundle).map_err(|e| e.to_string())?;
    let status = daemon.status().map_err(|e| e.to_string())?;
    let doctor = daemon.doctor();
    if status["ready"] != serde_json::Value::Bool(true)
        || doctor["ok"] != serde_json::Value::Bool(true)
    {
        return Err("synthetic bundle not ready".into());
    }
    Ok(())
}

struct QuietHandler;
impl SenseHandler for QuietHandler {
    fn outbound(&self, _params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Ok(DeliveryReceipt {
            external_message_id: "bench-1".into(),
            delivered_at: 1,
            other_message_ids: vec![],
        })
    }
}

struct QuietRunner;
impl TurnRunner for QuietRunner {
    fn run(&self, _req: &TurnRequest, _on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        TurnReply::Silent
    }
    fn resume(
        &self,
        _session_id: &str,
        _decision: &ApprovalDecision,
        _cancel: &CancelToken,
    ) -> TurnReply {
        TurnReply::Silent
    }
}

/// Helper mode `--idle-daemon`: opens `Daemon` + `ArcStore` + `Host`, connects `senses` mock
/// senses over in-memory duplex links, prints `READY <pid>`, and waits for stdin EOF.
pub fn run_idle_daemon(bundle: &Path, senses: usize) -> Result<(), String> {
    let daemon = Daemon::open(bundle).map_err(|e| e.to_string())?;
    let _ = daemon.migrate_arc().map_err(|e| e.to_string())?;
    let staging = bundle.join("state").join("staging");
    std::fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let store = ArcStore::open_bundle(bundle).map_err(|e| e.to_string())?;

    let mut host_cfg = HostConfig::new(&daemon.bundle().agent.name, MediaPolicy::new(&staging));
    let mut friend_ids = Vec::new();
    for i in 0..senses {
        let sid = format!("mock-sense-{i}");
        let transport = format!("mock-transport-{i}");
        host_cfg.senses.push(SenseBinding::new(
            &sid,
            "bench-token",
            vec![TransportBinding {
                transport: transport.clone(),
                trust_ceiling: Trust::Family,
            }],
            true,
        ));
        friend_ids.push(ExternalId {
            provider: transport,
            external_id: "alex-synth-1".into(),
            tenant_id: None,
        });
    }
    let friends = StaticFriends(vec![FriendRecord {
        admission_state: None,
        kind: None,
        id: "friend-alex".into(),
        name: "Alex Synthetic".into(),
        trust_level: Trust::Family,
        external_ids: friend_ids,
    }]);
    let host = Host::new(HostParts {
        config: host_cfg,
        store,
        friends: Arc::new(friends),
        runner: Arc::new(QuietRunner),
        clock: Arc::new(SystemClock),
        telemetry: Arc::new(NullSink),
    });

    let mut clients: Vec<SenseClient> = Vec::with_capacity(senses);
    for i in 0..senses {
        let sid = format!("mock-sense-{i}");
        let h = host.clone();
        let connector = move || -> std::io::Result<Connection> {
            let (plugin_end, host_end) = duplex();
            let h = h.clone();
            std::thread::spawn(move || h.serve_connection(host_end));
            Ok(plugin_end)
        };
        let mut ccfg = ClientConfig::new(&sid, "bench-token", Capabilities::default());
        ccfg.reconnect = ReconnectPolicy {
            base: Duration::from_millis(10),
            max: Duration::from_millis(50),
        };
        let client = SenseClient::start(
            ccfg,
            Arc::new(connector),
            Arc::new(QuietHandler),
            Arc::new(NullSink),
        );
        if !client.wait_connected(Duration::from_secs(5)) {
            return Err(format!("mock sense `{sid}` failed to connect"));
        }
        clients.push(client);
    }

    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "READY {}", std::process::id());
    let _ = out.flush();

    // Block cleanly until parent closes stdin after sampling RSS.
    let mut buf = String::new();
    let _ = std::io::stdin().read_line(&mut buf);

    for client in clients {
        client.shutdown();
    }
    host.shutdown();
    Ok(())
}
