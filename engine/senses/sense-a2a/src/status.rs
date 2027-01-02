//! One read of a received A2A message, separate from intake and from the relay.

use crate::crypto::{
    A2AIdentity, BindingOptions, BindingOutcome, FriendsKind, OpenedEnvelope, SealedEnvelope,
    check_envelope_binding, decode_did_key, is_valid_binding_id, open_sealed_envelope, random_id,
    seal_envelope_as, verify_envelope_signature, x25519_public_from_ed25519,
};
use crate::seen::MemorySeenLedger;
use crate::sense::{DIRECT_BEFORE_RELAY, rpc_result};
use crate::server::Intake;
use ouro_sense_sdk::{
    A2aInboundStatusParams, A2aMessageStatus, ClientError, RpcError, code, now_ms,
};
use serde_json::{Value, json};

pub(crate) const METHOD: &str = "tasks/get";

fn open(sealed: &SealedEnvelope, recipient: &A2AIdentity, id: &str) -> Option<OpenedEnvelope> {
    let opened = open_sealed_envelope(sealed, recipient).ok()?;
    let signer = decode_did_key(&opened.signer_did)?;
    if opened.friends_kind != FriendsKind::Coordination
        || !verify_envelope_signature(&opened.envelope, &signer)
    {
        return None;
    }
    // Nothing is admitted by this read. Repeating an authenticated request only rereads the
    // same sender's status and the answer is always sealed back to that sender.
    match check_envelope_binding(
        &opened,
        &recipient.did,
        &MemorySeenLedger::default(),
        now_ms(),
        &BindingOptions::default(),
    ) {
        BindingOutcome::Accepted { binding_id, .. } if binding_id == id => Some(opened),
        _ => None,
    }
}

pub(crate) fn answer(intake: &Intake, rpc: &Value) -> Result<SealedEnvelope, (u16, RpcError)> {
    let unauthorized = || {
        (
            401,
            RpcError::new(
                code::UNAUTHENTICATED,
                "signed and sealed status request required",
            ),
        )
    };
    let sealed: SealedEnvelope =
        serde_json::from_value(rpc["params"]["sealed"].clone()).map_err(|_| unauthorized())?;
    let id = rpc["id"].as_str().ok_or_else(unauthorized)?;
    let opened = open(&sealed, &intake.identity, id).ok_or_else(unauthorized)?;
    let task = opened.envelope["statusFor"]
        .as_str()
        .filter(|s| is_valid_binding_id(s))
        .ok_or_else(|| {
            (
                400,
                RpcError::new(code::INVALID_PARAMS, "invalid A2A message id"),
            )
        })?;
    let sender = opened.signer_did;
    let sender_key = decode_did_key(&sender)
        .and_then(|key| x25519_public_from_ed25519(&key))
        .ok_or_else(unauthorized)?;
    // A read should spend only part of the existing direct-peer budget, not hold up the server
    // waiting for an unresponsive daemon. Sender-side HTTP remains bounded separately.
    let status = intake
        .client
        .a2a_inbound_status(
            &A2aInboundStatusParams {
                sender_did: sender.clone(),
                message_id: task.into(),
            },
            DIRECT_BEFORE_RELAY / 4,
        )
        .map_err(|e| match e {
            ClientError::Rejected(e) if e.code == code::METHOD_NOT_FOUND => (
                501,
                RpcError::new(
                    code::METHOD_NOT_FOUND,
                    "the receiver's daemon does not support message status",
                ),
            ),
            _ => (
                503,
                RpcError::new(
                    code::RETRYABLE,
                    "the receiver's daemon could not read message status",
                ),
            ),
        })?;
    seal_envelope_as(
        &json!({"issuedAtMs": now_ms(), "statusFor": task, "taskStatus": status}),
        FriendsKind::Coordination,
        &intake.identity,
        &sender,
        &sender_key,
        id,
    )
    .map_err(|_| {
        (
            500,
            RpcError::new(code::INTERNAL_ERROR, "could not seal message status"),
        )
    })
}

pub(crate) fn lookup(
    agent: &ureq::Agent,
    url: &str,
    peer: &str,
    sender: &A2AIdentity,
    task: &str,
) -> Result<Option<A2aMessageStatus>, RpcError> {
    let unsupported = || {
        RpcError::new(
            code::UNSUPPORTED,
            "The receiver does not support this status lookup. Check again after the receiving agent is updated.",
        )
    };
    let unreachable = || {
        RpcError::new(
            code::RETRYABLE,
            "The receiver could not be reached for status. Run `sent_message_status` again when it is back; this is not a reason to resend.",
        )
    };
    let unverified = || {
        RpcError::new(
            code::UNCONFIRMED,
            "The receiver did not return verifiable status. Check its peer address and identity before looking up the message again.",
        )
    };
    let key = decode_did_key(peer)
        .and_then(|key| x25519_public_from_ed25519(&key))
        .ok_or_else(unverified)?;
    let id = random_id().map_err(|e| RpcError::new(code::INTERNAL_ERROR, e))?;
    let sealed = seal_envelope_as(
        &json!({"issuedAtMs": now_ms(), "statusFor": task}),
        FriendsKind::Coordination,
        sender,
        peer,
        &key,
        &id,
    )
    .map_err(|e| RpcError::new(code::INTERNAL_ERROR, e))?;
    let request =
        json!({"jsonrpc": "2.0", "id": id, "method": METHOD, "params": {"sealed": sealed}});
    let response = match agent
        .post(url)
        .timeout(DIRECT_BEFORE_RELAY)
        .set("Content-Type", "application/json")
        .send_string(&request.to_string())
    {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(ureq::Error::Transport(_)) => return Err(unreachable()),
    };
    let http = response.status();
    let body = response.into_string().map_err(|_| unverified())?;
    let result = match rpc_result(http, &body, &id) {
        Some(Ok(result)) if http == 200 => result,
        // The v1 endpoint expects an id and task token, not a sealed status request.
        Some(Err(error))
            if matches!(
                error["code"].as_i64(),
                Some(code::METHOD_NOT_FOUND | code::INVALID_PARAMS)
            ) =>
        {
            return Err(unsupported());
        }
        Some(Err(error)) if error["code"] == code::RETRYABLE => {
            return Err(RpcError::new(
                code::RETRYABLE,
                "The receiver answered but could not read its message journal. Run `sent_message_status` again when its daemon is available.",
            ));
        }
        None if http >= 500 => return Err(unreachable()),
        _ => return Err(unverified()),
    };
    let sealed: SealedEnvelope = serde_json::from_value(result).map_err(|_| unverified())?;
    let reply = open(&sealed, sender, &id)
        .filter(|reply| reply.signer_did == peer && reply.envelope["statusFor"] == task)
        .ok_or_else(unverified)?;
    let status = reply.envelope.get("taskStatus").ok_or_else(unverified)?;
    serde_json::from_value(status.clone()).map_err(|_| unverified())
}
