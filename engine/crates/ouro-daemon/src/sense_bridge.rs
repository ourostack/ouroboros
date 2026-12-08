//! Bridges `ouro-sense-host` into `ouro-daemon` without double-journaling.
//!
//! `ouro-sense-host::Host` owns inbound journaling, turn attempts, per-conversation queues,
//! outbound `attempted` side-effect journaling, and the non-LLM pause switch (`control_flags`
//! key `"paused"` in `ouro-arc`). `DaemonTurnRunner` delegates execution to
//! `Daemon::run_turn_unjournaled` / `Daemon::resume_with_cancel`, propagating caller trust and
//! cancellation cleanly.

use crate::{Daemon, TurnRequest};
use ouro_core::{CancelToken, ModelExecutor, Trust};
use ouro_mind::LaneName;
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::BundleFriends;
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::runner::{
    ApprovalDecision, ApprovalPrompt, TurnReply, TurnRequest as SenseTurnRequest, TurnRunner,
};
use serde_json::{Value, json};
use std::sync::Arc;

/// Implements `ouro_sense_host::runner::TurnRunner` directly against `Daemon`'s unified turn
/// loop without double-journaling inbound or turn-attempt records.
pub struct DaemonTurnRunner {
    daemon: Arc<Daemon>,
    model: Arc<dyn ModelExecutor>,
    lane: LaneName,
}

impl DaemonTurnRunner {
    pub fn new(daemon: Arc<Daemon>, model: Arc<dyn ModelExecutor>, lane: LaneName) -> Self {
        Self {
            daemon,
            model,
            lane,
        }
    }
}

fn reply_from_report(report: crate::TurnReport) -> TurnReply {
    if let Some(a) = report.approval {
        let min_trust = a
            .get("min_approver_trust")
            .and_then(|v| serde_json::from_value::<Trust>(v.clone()).ok())
            .unwrap_or(Trust::Friend);
        return TurnReply::NeedsApproval(ApprovalPrompt {
            checkpoint_id: a["checkpoint_id"].as_str().unwrap_or_default().into(),
            digest: a["digest"].as_str().unwrap_or_default().into(),
            summary: format!("Run `{}`", a["tool"].as_str().unwrap_or("tool")),
            min_trust,
            expires_at_ms: a["expires_at_ms"].as_u64().unwrap_or(0),
        });
    }
    match report.status.as_str() {
        "completed" | "completed_truncated" => {
            if report.text.trim().is_empty() {
                TurnReply::Silent
            } else {
                TurnReply::Text(report.text)
            }
        }
        "cancelled" => TurnReply::Silent,
        other => TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: if report.text.is_empty() {
                format!("turn ended with status `{other}`")
            } else {
                report.text
            },
        },
    }
}

fn reply_from_error(err: crate::DaemonError) -> TurnReply {
    match err {
        crate::DaemonError::Turn(ouro_core::turn::TurnError::Model(ref me)) => TurnReply::Failed {
            retryable: me.is_outage(),
            outage: me.is_outage(),
            detail: err.to_string(),
        },
        other => TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: other.to_string(),
        },
    }
}

impl TurnRunner for DaemonTurnRunner {
    fn run(&self, req: &SenseTurnRequest, _on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        let mut turn = TurnRequest::new(&req.session_id, &req.text);
        turn.lane = self.lane;
        turn.trust = req.sender.effective;
        match self.daemon.run_turn_unjournaled_arc(
            &turn,
            Arc::clone(&self.model),
            req.cancel.clone(),
        ) {
            Ok(report) => reply_from_report(report),
            Err(err) => reply_from_error(err),
        }
    }

    fn resume(
        &self,
        session_id: &str,
        decision: &ApprovalDecision,
        cancel: &CancelToken,
    ) -> TurnReply {
        let answer = ouro_core::policy::ApprovalAnswer {
            checkpoint_id: decision.checkpoint_id.clone(),
            digest: decision.digest.clone(),
            approved: decision.approved,
            actor_trust: decision.actor_trust,
        };
        let mut req = TurnRequest::new(session_id, "");
        req.lane = self.lane;
        req.trust = decision.actor_trust;
        match self.daemon.resume_with_cancel_arc(
            &req,
            &answer,
            Arc::clone(&self.model),
            cancel.clone(),
        ) {
            Ok(report) => reply_from_report(report),
            Err(err) => reply_from_error(err),
        }
    }
}

fn default_ceiling(sense_id: &str) -> Trust {
    match sense_id {
        "voice" | "pstn" => Trust::Acquaintance,
        "a2a" | "mail" => Trust::Friend,
        _ => Trust::Family,
    }
}

fn parse_trust(s: &str) -> Option<Trust> {
    match s {
        "stranger" => Some(Trust::Stranger),
        "acquaintance" => Some(Trust::Acquaintance),
        "friend" => Some(Trust::Friend),
        "family" => Some(Trust::Family),
        _ => None,
    }
}

/// Derives `HostConfig` from `agent.json`'s `senses` section plus any extra runtime bindings.
pub fn host_config_from_daemon(daemon: &Daemon, extra_bindings: Vec<SenseBinding>) -> HostConfig {
    let media_dir = daemon.bundle().root().join("state").join("media");
    let mut cfg = HostConfig::new(&daemon.bundle().agent.name, MediaPolicy::new(&media_dir));
    cfg.lane = "outward".into();
    if let Some(m) = &daemon.bundle().agent.outward.model {
        cfg.model = m.clone();
    }
    for (name, sc) in &daemon.bundle().agent.senses {
        if !sc.enabled {
            continue;
        }
        if extra_bindings.iter().any(|b| b.sense_id == *name) {
            continue;
        }
        if let Some(sha) = sc.settings.get("token_sha256").and_then(Value::as_str) {
            let ceiling = sc
                .settings
                .get("trust_ceiling")
                .and_then(Value::as_str)
                .and_then(parse_trust)
                .unwrap_or_else(|| default_ceiling(name));
            let transport = sc
                .settings
                .get("transport")
                .and_then(Value::as_str)
                .unwrap_or(name);
            let idempotent = sc
                .settings
                .get("idempotent_outbound")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            cfg.senses.push(SenseBinding {
                sense_id: name.clone(),
                token_sha256: sha.to_string(),
                transports: vec![TransportBinding {
                    transport: transport.to_string(),
                    trust_ceiling: ceiling,
                }],
                idempotent_outbound: idempotent,
            });
        }
    }
    cfg.senses.extend(extra_bindings);
    cfg
}

/// Constructs a live `ouro_sense_host::host::Host` wired into `daemon`.
pub fn build_sense_host(
    daemon: Arc<Daemon>,
    model: Arc<dyn ModelExecutor>,
    lane: LaneName,
    extra_bindings: Vec<SenseBinding>,
) -> crate::Result<Host> {
    let store = daemon.arc_store()?;
    let config = host_config_from_daemon(&daemon, extra_bindings);
    let friends = Arc::new(BundleFriends::new(daemon.bundle().root()));
    let clock = daemon.clock();
    let telemetry = daemon.telemetry_sink();
    let runner = Arc::new(DaemonTurnRunner::new(daemon, model, lane));
    Ok(Host::new(HostParts {
        config,
        store,
        friends,
        runner,
        clock,
        telemetry,
    }))
}

/// Renders the unified senses status payload combining `agent.json` declarations, live
/// `ouro-sense-host` connections/health, and the durable non-LLM pause switch.
pub fn senses_snapshot(daemon: &Daemon, host: Option<&Host>) -> Value {
    let paused = daemon.is_paused();
    let mut entries = Vec::new();
    for (name, sc) in &daemon.bundle().agent.senses {
        let connected = host.is_some_and(|h| h.is_connected(name));
        let health_report = host.and_then(|h| h.health(name));
        let health = health_report.as_ref().map(|h| {
            json!({
                "status": h.status,
                "detail": h.detail,
            })
        });
        let status = if let Some(h) = &health_report {
            serde_json::to_value(h.status)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "running".into())
        } else if connected {
            "connected".into()
        } else if sc.enabled {
            "configured".into()
        } else {
            "disabled".into()
        };
        let sense_paused = paused || daemon.is_sense_paused(name);
        entries.push(json!({
            "id": name,
            "name": name,
            "status": status,
            "paused": sense_paused,
            "enabled": sc.enabled,
            "connected": connected,
            "health": health,
        }));
    }
    json!({
        "paused": paused,
        "senses": entries,
    })
}
