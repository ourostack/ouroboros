//! Wires `ouro-daemon` cleanly into `ouro-mcp` (`mcp-serve`, loopback MCP HTTP, `acp-serve`,
//! and `ui://ouro/*` Composed UI App Views) with real diary/arc search and real in-process
//! sub-agent delegation.

use crate::{Daemon, TurnReport, TurnRequest};
use ouro_core::policy::ApprovalAnswer;
use ouro_core::{CancelToken, ModelExecutor, Trust};
use ouro_mcp::{
    AcpStopReason, AgentDriver, ApprovalRequest, DEFAULT_MAX_BODY, DriverEvent, DriverOutcome,
    HttpServer, McpError, McpServer, OuroBackend, TurnDriver, TurnResult, serve_acp, serve_stdio,
};
use ouro_mind::LaneName;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::sync::Arc;

pub struct DaemonMcpDriver {
    daemon: Arc<Daemon>,
    model: Arc<dyn ModelExecutor>,
    lane: LaneName,
    trust: Trust,
}

impl DaemonMcpDriver {
    pub fn new(
        daemon: Arc<Daemon>,
        model: Arc<dyn ModelExecutor>,
        lane: LaneName,
        trust: Trust,
    ) -> Self {
        Self {
            daemon,
            model,
            lane,
            trust,
        }
    }

    fn turn(&self, session: &str, message: &str) -> Result<TurnReport, String> {
        let mut req = TurnRequest::new(session, message);
        req.lane = self.lane;
        req.trust = self.trust;
        self.daemon
            .run_turn_arc(&req, Arc::clone(&self.model))
            .map_err(|e| e.to_string())
    }
}

impl TurnDriver for DaemonMcpDriver {
    fn run_turn(&self, session: &str, message: &str) -> Result<TurnResult, McpError> {
        let r = self.turn(session, message).map_err(McpError::Protocol)?;
        Ok(TurnResult {
            status: r.status,
            text: r.text,
            approval: r.approval,
        })
    }

    fn status(&self) -> Value {
        self.daemon
            .status()
            .unwrap_or_else(|e| json!({"ready": false, "error": e.to_string()}))
    }

    fn search(&self, query: &str) -> Value {
        self.daemon.search(query)
    }

    fn delegate(&self, task: &str) -> Value {
        match self.daemon.delegate_subagent(
            "mcp",
            task,
            self.lane,
            self.trust,
            Arc::clone(&self.model),
        ) {
            Ok(v) => v,
            Err(e) => json!({"status": "failed", "error": e.to_string()}),
        }
    }

    fn approvals(&self) -> Value {
        self.daemon
            .approvals_snapshot()
            .unwrap_or_else(|e| json!({"approvals": [], "error": e.to_string()}))
    }

    fn obligations(&self) -> Value {
        self.daemon.obligations_snapshot().unwrap_or_else(
            |e| json!({"outward": [], "inner": [], "total": 0, "error": e.to_string()}),
        )
    }

    fn senses(&self) -> Value {
        self.daemon.senses_snapshot(None)
    }

    fn composed_ui(&self, view: &str) -> Option<Value> {
        self.daemon
            .composed_ui_view(view, None)
            .ok()
            .and_then(|v| v.pointer("/structuredContent/ouro").cloned())
    }
}

fn stop_for(status: &str) -> AcpStopReason {
    match status {
        "cancelled" => AcpStopReason::Cancelled,
        "completed_truncated" => AcpStopReason::MaxTokens,
        "budget_exceeded" | "timed_out" | "loop_broken" => AcpStopReason::Refusal,
        _ => AcpStopReason::EndTurn,
    }
}

fn outcome(report: Result<TurnReport, String>, emit: &mut dyn FnMut(DriverEvent)) -> DriverOutcome {
    match report {
        Ok(r) => {
            if !r.text.is_empty() {
                emit(DriverEvent::Text(r.text.clone()));
            }
            if let Some(a) = r.approval {
                return DriverOutcome {
                    stop: AcpStopReason::EndTurn,
                    approval: Some(ApprovalRequest {
                        id: a["checkpoint_id"].as_str().unwrap_or_default().to_string(),
                        title: "Approve this action".into(),
                        detail: a,
                    }),
                };
            }
            DriverOutcome::done(stop_for(&r.status))
        }
        Err(e) => {
            emit(DriverEvent::Text(format!("The turn could not run: {e}")));
            DriverOutcome::done(AcpStopReason::Refusal)
        }
    }
}

impl AgentDriver for DaemonMcpDriver {
    fn prompt(
        &self,
        session_id: &str,
        text: &str,
        emit: &mut dyn FnMut(DriverEvent),
        cancel: &CancelToken,
    ) -> DriverOutcome {
        if cancel.is_cancelled() {
            return DriverOutcome::done(AcpStopReason::Cancelled);
        }
        outcome(self.turn(session_id, text), emit)
    }

    fn answer_approval(
        &self,
        session_id: &str,
        approval: &ApprovalRequest,
        allowed: bool,
        emit: &mut dyn FnMut(DriverEvent),
        cancel: &CancelToken,
    ) -> DriverOutcome {
        let answer = ApprovalAnswer {
            checkpoint_id: approval.id.clone(),
            digest: approval.detail["digest"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            approved: allowed,
            actor_trust: self.trust,
        };
        let mut req = TurnRequest::new(session_id, "");
        req.lane = self.lane;
        let report = self
            .daemon
            .resume_with_cancel_arc(&req, &answer, Arc::clone(&self.model), cancel.clone())
            .map_err(|e| e.to_string());
        outcome(report, emit)
    }
}

pub fn build_mcp_server(driver: DaemonMcpDriver) -> Arc<McpServer> {
    McpServer::new(Arc::new(OuroBackend::new(driver)))
}

pub fn serve_mcp_stdio(
    driver: DaemonMcpDriver,
    reader: &mut dyn Read,
    writer: Box<dyn Write + Send>,
) -> std::io::Result<()> {
    let server = build_mcp_server(driver);
    serve_stdio(&server, reader, writer)
}

pub fn bind_mcp_http(
    addr: &str,
    driver: DaemonMcpDriver,
    bearer_token: Option<String>,
) -> Result<HttpServer, McpError> {
    let server = build_mcp_server(driver);
    HttpServer::bind_with_auth(addr, server, bearer_token, DEFAULT_MAX_BODY)
}

pub fn serve_acp_stdio(
    driver: &DaemonMcpDriver,
    reader: &mut dyn Read,
    writer: Box<dyn Write + Send>,
) -> std::io::Result<()> {
    serve_acp(reader, writer, driver)
}
