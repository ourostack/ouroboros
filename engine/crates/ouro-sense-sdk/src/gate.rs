//! Plugin-side enforcement of the host-frame rules: replay protection and the
//! authorize-before-execute gate for consequential actions.

use crate::protocol::{
    ActionAuthorize, ActionRequest, Capabilities, Decision, HostMeta, RpcError, code,
};
use std::collections::HashMap;

/// Rejects host frames with a wrong session nonce or a non-increasing sequence.
#[derive(Debug)]
pub struct ReplayGuard {
    nonce: String,
    last_seq: u64,
}

impl ReplayGuard {
    pub fn new(nonce: &str) -> Self {
        Self {
            nonce: nonce.into(),
            last_seq: 0,
        }
    }

    pub fn check(&mut self, meta: &HostMeta) -> Result<(), RpcError> {
        if meta.nonce != self.nonce {
            return Err(RpcError::new(
                code::REPLAY,
                "frame carries another session nonce",
            ));
        }
        if meta.seq <= self.last_seq {
            return Err(RpcError::new(
                code::REPLAY,
                format!("sequence {} is not after {}", meta.seq, self.last_seq),
            ));
        }
        self.last_seq = meta.seq;
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
pub enum Admission {
    Execute(ActionRequest),
    AwaitAuthorization,
    Refuse(RpcError),
}

/// Holds consequential actions until a matching `granted` frame for that exact request id
/// arrives; an expired, denied or digest-mismatched authorization is a typed refusal.
#[derive(Debug, Default)]
pub struct ActionGate {
    pending: HashMap<String, ActionRequest>,
}

impl ActionGate {
    pub fn admit(&mut self, request: ActionRequest, caps: &Capabilities, now_ms: u64) -> Admission {
        if !caps.actions.iter().any(|a| a == request.action.as_str()) {
            return Admission::Refuse(RpcError::new(
                code::UNSUPPORTED,
                format!(
                    "action `{}` is not a declared capability",
                    request.action.as_str()
                ),
            ));
        }
        if request.deadline <= now_ms {
            return Admission::Refuse(RpcError::new(code::TERMINAL, "action deadline passed"));
        }
        if request.action.needs_authorization() {
            self.pending.insert(request.request_id.clone(), request);
            return Admission::AwaitAuthorization;
        }
        Admission::Execute(request)
    }

    pub fn authorize(
        &mut self,
        frame: &ActionAuthorize,
        now_ms: u64,
    ) -> Result<ActionRequest, RpcError> {
        let Some(request) = self.pending.remove(&frame.request_id) else {
            return Err(RpcError::new(
                code::FORBIDDEN,
                "no pending action for this authorization",
            ));
        };
        if frame.decision != Decision::Granted {
            return Err(RpcError::new(code::FORBIDDEN, "authorization denied"));
        }
        if frame.expires_at <= now_ms || request.deadline <= now_ms {
            return Err(RpcError::new(code::FORBIDDEN, "authorization expired"));
        }
        if frame.approval_digest.as_deref() != Some(request.digest().as_str()) {
            return Err(RpcError::new(
                code::FORBIDDEN,
                "approval digest does not match the pending action",
            ));
        }
        Ok(request)
    }

    pub fn cancel(&mut self, request_id: &str) -> bool {
        self.pending.remove(request_id).is_some()
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}
