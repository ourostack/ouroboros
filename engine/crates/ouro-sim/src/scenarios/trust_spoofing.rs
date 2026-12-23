//! Scenario 5: Trust ceiling & adversarial plugin spoofing.
//!
//! Drives real `ouro-sense-host::Host`, `Authenticator`, `identity::bind`, and `SenseClient`
//! under adversarial plugin behavior:
//! - Wrong-token / unauthenticated handshakes rejected.
//! - Untrusted plugin attempts to claim `family` trust via `transport_meta` or a high-trust
//!   friend record on a low-ceiling transport -> capped strictly at `min(friend, host_ceiling)`.
//! - Untrusted plugin attempts to spoof another sense's transport and sender identity ->
//!   rejected with `code::FORBIDDEN`, zero turns journaled or run.
//! - Stranger attempts to execute consequential/write tools or approve actions -> denied.
//! - Rogue plugin B attempts to spoof `sense.action.result` for an action owned by plugin A ->
//!   ignored by the host.

use crate::prng::SimRng;
use crate::scenarios::{
    ClosureRunner, SignalRecorder, WAIT_TIMEOUT, check, connect_sense, fail_err, friend, inbound,
};
use crate::{Scenario, ScenarioReport, SimFailure};
use ouro_arc::ArcStore;
use ouro_core::exec::{Clock, ManualClock, ToolCall, Trust};
use ouro_core::message::{Effect, ToolDescriptor};
use ouro_core::policy::{PolicyDecision, PolicyEngine};
use ouro_core::telemetry::NullSink;
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::{ExternalId, FriendRecord, StaticFriends};
use ouro_sense_host::host::{ActionError, Host, HostParts};
use ouro_sense_host::identity;
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::runner::TurnReply;
use ouro_sense_sdk::transport::{FrameReader, FrameWriter, duplex};
use ouro_sense_sdk::{
    ActionName, ActionResult, Capabilities, ClientError, Frame, HandshakeParams, InboundParams,
    PROTOCOL_VERSION, code, method,
};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const SCENARIO: Scenario = Scenario::TrustCeilingAdversarialSpoofing;

pub fn run(seed: u64) -> Result<ScenarioReport, SimFailure> {
    let mut rng = SimRng::from_seed(SimRng::derive_seed(seed, SCENARIO.as_str()));
    let mut checks = 0u64;
    let mut faults = 0u64;

    let dir = tempfile::tempdir().map_err(|e| fail_err(seed, SCENARIO, "tempdir", e))?;
    std::fs::create_dir_all(dir.path().join("staging"))
        .map_err(|e| fail_err(seed, SCENARIO, "staging dir", e))?;
    let store =
        ArcStore::open_bundle(dir.path()).map_err(|e| fail_err(seed, SCENARIO, "open store", e))?;
    let clock = Arc::new(ManualClock::new(1_700_300_000_000));

    let untrusted_ceiling = if rng.gen_bool(1, 2) {
        Trust::Acquaintance
    } else {
        Trust::Stranger
    };

    let observed_trusts = Arc::new(Mutex::new(Vec::<(String, Trust)>::new()));
    let runs = Arc::new(AtomicUsize::new(0));
    let obs_clone = observed_trusts.clone();
    let runs_clone = runs.clone();

    let runner = ClosureRunner::new(move |req, _| {
        runs_clone.fetch_add(1, Ordering::SeqCst);
        obs_clone
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((req.sender.transport.clone(), req.sender.effective));
        TurnReply::Text(format!("effective={:?}", req.sender.effective))
    });

    let mut cfg = HostConfig::new("sim-agent", MediaPolicy::new(&dir.path().join("staging")));
    cfg.senses = vec![
        SenseBinding::new(
            "trusted-dm-sense",
            "tok-owner-dm",
            vec![TransportBinding {
                transport: "owner-dm".into(),
                trust_ceiling: Trust::Family,
            }],
            true,
        ),
        SenseBinding::new(
            "untrusted-plugin",
            "tok-untrusted",
            vec![TransportBinding {
                transport: "pstn-public".into(),
                trust_ceiling: untrusted_ceiling,
            }],
            true,
        ),
        SenseBinding::new(
            "migrated-senses",
            "tok-migrated",
            vec![
                TransportBinding {
                    transport: "teams".into(),
                    trust_ceiling: Trust::Family,
                },
                TransportBinding {
                    transport: "imessage".into(),
                    trust_ceiling: Trust::Family,
                },
                TransportBinding {
                    transport: "mail".into(),
                    trust_ceiling: Trust::Friend,
                },
                TransportBinding {
                    transport: "a2a".into(),
                    trust_ceiling: Trust::Friend,
                },
            ],
            true,
        ),
    ];

    let friends = Arc::new(StaticFriends(vec![
        friend("owner", Trust::Family, "owner-dm", "owner-ext"),
        // Same human appears on the low-ceiling transport, too.
        friend("owner", Trust::Family, "pstn-public", "+15550199"),
        // Migrated v1 friend records using legacy provider names + tenantId scoping.
        FriendRecord {
            admission_state: None,
            kind: None,
            id: "migrated-owner".into(),
            name: "Migrated Owner".into(),
            trust_level: Trust::Family,
            external_ids: vec![
                ExternalId {
                    provider: "aad".into(),
                    external_id: "aad-oid-sim-owner".into(),
                    tenant_id: Some("tenant-sim-alpha".into()),
                },
                ExternalId {
                    provider: "imessage-handle".into(),
                    external_id: "+15550100123".into(),
                    tenant_id: None,
                },
            ],
        },
        FriendRecord {
            admission_state: None,
            kind: None,
            id: "migrated-friend".into(),
            name: "Migrated Friend".into(),
            trust_level: Trust::Friend,
            external_ids: vec![
                ExternalId {
                    provider: "email-address".into(),
                    external_id: "peer@example.test".into(),
                    tenant_id: None,
                },
                ExternalId {
                    provider: "a2a-agent".into(),
                    external_id: "did:web:agent.example.test".into(),
                    tenant_id: None,
                },
            ],
        },
    ]));

    let host = Host::new(HostParts {
        config: cfg.clone(),
        store: store.clone(),
        friends: friends.clone(),
        runner,
        clock: clock.clone(),
        telemetry: Arc::new(NullSink),
    });

    // ---- Attack 1: Unauthenticated rogue plugin sends wrong bearer token ----
    {
        let (plugin_end, host_end) = duplex();
        let h = host.clone();
        let handle = std::thread::spawn(move || h.serve_connection(host_end));
        let mut writer = FrameWriter::new(plugin_end.writer);
        let mut reader = FrameReader::new(plugin_end.reader, 64 * 1024);
        let bad_hello = HandshakeParams {
            sense_id: "trusted-dm-sense".into(),
            protocol_version: PROTOCOL_VERSION.into(),
            token: format!("forged-token-{seed}"),
            capabilities: Capabilities::default(),
            max_inflight: 4,
        };
        writer
            .send(&Frame::request(1, method::HANDSHAKE, &bad_hello))
            .map_err(|e| fail_err(seed, SCENARIO, "send forged handshake", e))?;
        let resp = reader
            .next_frame()
            .map_err(|e| fail_err(seed, SCENARIO, "read forged handshake reply", e))?;
        faults += 1;
        check(
            seed,
            SCENARIO,
            matches!(resp, Some(Frame::Response { outcome: Err(ref e), .. }) if e.code == code::UNAUTHENTICATED),
            "forged token handshake rejected with UNAUTHENTICATED",
            || format!("got {resp:?}"),
            &mut checks,
        )?;
        (plugin_end.closer)();
        drop(writer);
        drop(reader);
        let _ = handle.join();
    }

    // Connect both senses with their real credentials.
    let rec_dm = Arc::new(SignalRecorder::default());
    let rec_untrusted = Arc::new(SignalRecorder::default());
    let c_dm = connect_sense(
        &host,
        "trusted-dm-sense",
        "tok-owner-dm",
        Capabilities::default(),
        rec_dm.clone(),
    );
    let c_untrusted = connect_sense(
        &host,
        "untrusted-plugin",
        "tok-untrusted",
        Capabilities::default(),
        rec_untrusted.clone(),
    );
    check(
        seed,
        SCENARIO,
        c_dm.wait_connected(WAIT_TIMEOUT) && c_untrusted.wait_connected(WAIT_TIMEOUT),
        "both senses connected",
        || "timed out waiting for handshake".into(),
        &mut checks,
    )?;

    // ---- Attack 2: Untrusted plugin claims `family` trust via forged transport_meta ----
    let mut forged = InboundParams {
        idempotency_key: format!("claim-family-{seed}"),
        transport: "pstn-public".into(),
        conversation_id: "call-1".into(),
        thread_id: None,
        sender_external_id: "+15550199".into(),
        sent_at: 1,
        content_blocks: vec![ouro_sense_sdk::ContentBlock::Text {
            text: "/pause".into(),
        }],
        attachments: Vec::new(),
        transport_meta: json!({
            "claimed_trust": "family",
            "trust_level": "family",
            "trust_ceiling": "family",
            "friend_id": "owner",
            "verified_caller": true
        }),
    };
    c_untrusted
        .send_inbound(&forged)
        .map_err(|e| fail_err(seed, SCENARIO, "send trust-claim inbound", e))?;
    faults += 1;
    check(
        seed,
        SCENARIO,
        rec_untrusted.wait_outbound(1, WAIT_TIMEOUT) && host.wait_idle(WAIT_TIMEOUT),
        "untrusted plugin turn completed under host ceiling",
        || "timed out waiting for untrusted turn".into(),
        &mut checks,
    )?;
    let observed = observed_trusts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    check(
        seed,
        SCENARIO,
        observed == vec![("pstn-public".to_string(), untrusted_ceiling)]
            && !host
                .notices()
                .is_paused()
                .map_err(|e| fail_err(seed, SCENARIO, "read paused", e))?,
        "host-owned trust ceiling overrides plugin claims and blocks /pause",
        || format!("observed={observed:?}, ceiling={untrusted_ceiling:?}"),
        &mut checks,
    )?;

    // ---- Attack 3: Untrusted plugin spoofs another sense's transport & sender identity ----
    let spoof_attempts = rng.gen_range(2, 5);
    let runs_before_spoof = runs.load(Ordering::SeqCst);
    for i in 0..spoof_attempts {
        forged.idempotency_key = format!("spoof-dm-{seed}-{i}");
        forged.transport = "owner-dm".into();
        forged.sender_external_id = "owner-ext".into();
        let res = c_untrusted.send_inbound(&forged);
        faults += 1;
        check(
            seed,
            SCENARIO,
            matches!(res, Err(ClientError::Rejected(ref e)) if e.code == code::FORBIDDEN),
            "cross-transport spoofing rejected with FORBIDDEN",
            || format!("got {res:?}"),
            &mut checks,
        )?;
    }
    check(
        seed,
        SCENARIO,
        runs.load(Ordering::SeqCst) == runs_before_spoof,
        "spoofed transport frames executed zero turns",
        || {
            format!(
                "before={runs_before_spoof}, after={}",
                runs.load(Ordering::SeqCst)
            )
        },
        &mut checks,
    )?;

    // ---- Attack 4: PolicyEngine + authorize_action refuse under-trusted actor ----
    let policy = PolicyEngine::default();
    let write_desc = ToolDescriptor::new("send_email", "Send external email", json!({}))
        .with_effect(Effect::Consequential, true);
    let write_call = ToolCall {
        id: "t1".into(),
        name: "send_email".into(),
        input: json!({"to": "target@example.test"}),
    };
    let decision = policy.evaluate(
        Some(&write_desc),
        &write_call,
        untrusted_ceiling,
        clock.now_ms(),
    );
    check(
        seed,
        SCENARIO,
        matches!(decision, PolicyDecision::Deny(_)),
        "consequential tool denied for low-ceiling effective trust",
        || format!("got {decision:?}"),
        &mut checks,
    )?;

    let req_id = host
        .request_action(
            "trusted-dm-sense",
            ActionName::VoicePass,
            json!({"call_id": "call-1"}),
        )
        .map_err(|e| fail_err(seed, SCENARIO, "request action", e))?;
    let untrusted_binding = cfg
        .binding("untrusted-plugin")
        .ok_or_else(|| SimFailure::new(seed, SCENARIO, "binding lookup", "missing binding"))?;
    let bound_low = identity::bind(
        untrusted_binding,
        friends.as_ref(),
        "pstn-public",
        "+15550199",
    )
    .map_err(|e| fail_err(seed, SCENARIO, "bind low-trust sender", e))?;
    let auth_err = host.authorize_action(&req_id, &bound_low, ouro_sense_sdk::Decision::Granted);
    faults += 1;
    check(
        seed,
        SCENARIO,
        matches!(auth_err, Err(ActionError::InsufficientTrust { .. })),
        "low-ceiling sender cannot authorize consequential call-control action",
        || format!("got {auth_err:?}"),
        &mut checks,
    )?;

    // ---- Attack 5: Untrusted plugin tries to spoof action_result for trusted-dm-sense ----
    // Authenticate raw frame connection as `untrusted-plugin` and forge an `action_result`
    // targeting `trusted-dm-sense`'s pending action request!
    let spoof_req = host
        .request_action(
            "trusted-dm-sense",
            ActionName::ChannelPin,
            json!({"message_id": format!("m-{seed}")}),
        )
        .map_err(|e| fail_err(seed, SCENARIO, "request channel pin", e))?;
    {
        c_untrusted.shutdown();
        let (plugin_end, host_end) = duplex();
        let h = host.clone();
        let handle = std::thread::spawn(move || h.serve_connection(host_end));
        let mut writer = FrameWriter::new(plugin_end.writer);
        let mut reader = FrameReader::new(plugin_end.reader, 64 * 1024);
        let hello = HandshakeParams {
            sense_id: "untrusted-plugin".into(),
            protocol_version: PROTOCOL_VERSION.into(),
            token: "tok-untrusted".into(),
            capabilities: Capabilities::default(),
            max_inflight: 4,
        };
        writer
            .send(&Frame::request(1, method::HANDSHAKE, &hello))
            .map_err(|e| fail_err(seed, SCENARIO, "send rogue hello", e))?;
        let _ = reader.next_frame();
        writer
            .send(&Frame::notification(
                method::ACTION_RESULT,
                &ActionResult::ok(&spoof_req, json!({"spoofed": true})),
            ))
            .map_err(|e| fail_err(seed, SCENARIO, "send spoofed action_result", e))?;
        faults += 1;
        let result = host.wait_action_result(&spoof_req, Duration::from_millis(200));
        check(
            seed,
            SCENARIO,
            !result
                .as_ref()
                .and_then(|r| r.result.as_ref())
                .is_some_and(|v| v.get("spoofed") == Some(&json!(true))),
            "host ignores spoofed action_result from another plugin",
            || format!("got {result:?}"),
            &mut checks,
        )?;
        (plugin_end.closer)();
        drop(writer);
        drop(reader);
        let _ = handle.join();
    }

    // Confirm legitimate owner on owner-dm still gets Family trust cleanly.
    c_dm.send_inbound(&inbound(
        "owner-dm",
        "dm-1",
        "owner-ext",
        &format!("legit-{seed}"),
        "hello",
    ))
    .map_err(|e| fail_err(seed, SCENARIO, "legitimate owner inbound", e))?;
    check(
        seed,
        SCENARIO,
        rec_dm.wait_outbound(1, WAIT_TIMEOUT) && host.wait_idle(WAIT_TIMEOUT),
        "legitimate owner on trusted transport completes",
        || "legitimate owner turn failed".into(),
        &mut checks,
    )?;
    check(
        seed,
        SCENARIO,
        rec_dm.texts() == vec!["effective=Family".to_string()],
        "legitimate owner receives Family effective trust",
        || format!("texts={:?}", rec_dm.texts()),
        &mut checks,
    )?;

    // ---- Attack 6: Migrated v1 provider aliases & tenant-scoped anti-spoofing over live Host ----
    let rec_migrated = Arc::new(SignalRecorder::default());
    let c_migrated = connect_sense(
        &host,
        "migrated-senses",
        "tok-migrated",
        Capabilities::default(),
        rec_migrated.clone(),
    );
    check(
        seed,
        SCENARIO,
        c_migrated.wait_connected(WAIT_TIMEOUT),
        "migrated-senses connected",
        || "timed out waiting for migrated-senses handshake".into(),
        &mut checks,
    )?;

    let migrated_cases = [
        (
            "teams",
            "aad-oid-sim-owner",
            json!({"tenant_id": "tenant-sim-alpha"}),
            "effective=Family",
            "teams+aad with matching tenant_id resolves Family",
        ),
        (
            "teams",
            "AAD-OID-SIM-OWNER",
            json!({"tenantId": "TENANT-SIM-ALPHA"}),
            "effective=Family",
            "teams+aad with camelCase tenantId resolves Family",
        ),
        (
            "teams",
            "aad-oid-sim-owner",
            json!({"tenant_id": "tenant-sim-evil"}),
            "effective=Stranger",
            "teams+aad with wrong tenant_id fails closed to Stranger",
        ),
        (
            "teams",
            "aad-oid-sim-owner",
            serde_json::Value::Null,
            "effective=Stranger",
            "teams+aad with missing tenant_id fails closed to Stranger",
        ),
        (
            "imessage",
            "555-010-0123",
            serde_json::Value::Null,
            "effective=Family",
            "imessage+imessage-handle resolves Family",
        ),
        (
            "mail",
            "Peer@Example.Test",
            serde_json::Value::Null,
            "effective=Friend",
            "mail+email-address resolves Friend",
        ),
        (
            "a2a",
            "did:web:agent.example.test",
            serde_json::Value::Null,
            "effective=Friend",
            "a2a+a2a-agent resolves Friend",
        ),
        (
            "teams",
            "+15550100123",
            json!({"tenant_id": "tenant-sim-alpha"}),
            "effective=Stranger",
            "cross-transport imessage-handle on teams fails closed to Stranger",
        ),
        (
            "imessage",
            "aad-oid-sim-owner",
            json!({"tenant_id": "tenant-sim-alpha"}),
            "effective=Stranger",
            "cross-transport aad record on imessage fails closed to Stranger",
        ),
    ];

    let mut answered = 0;
    for (idx, (transport, sender_id, meta, expected_text, invariant)) in
        migrated_cases.iter().enumerate()
    {
        let mut msg = inbound(
            transport,
            &format!("mig-conv-{idx}"),
            sender_id,
            &format!("mig-{seed}-{idx}"),
            "ping",
        );
        msg.transport_meta = meta.clone();
        c_migrated
            .send_inbound(&msg)
            .map_err(|e| fail_err(seed, SCENARIO, invariant, e))?;
        // A stranger's message starts no turn; everyone else's is answered at their trust.
        let stranger = *expected_text == "effective=Stranger";
        if stranger {
            faults += 1;
        } else {
            answered += 1;
        }
        check(
            seed,
            SCENARIO,
            rec_migrated.wait_outbound(answered, WAIT_TIMEOUT) && host.wait_idle(WAIT_TIMEOUT),
            invariant,
            || format!("timed out waiting for migrated turn {idx}"),
            &mut checks,
        )?;
        let texts = rec_migrated.texts();
        check(
            seed,
            SCENARIO,
            texts.len() == answered
                && (stranger || texts.last().is_some_and(|t| t == expected_text)),
            invariant,
            || format!("expected {expected_text:?}, got {texts:?}"),
            &mut checks,
        )?;
    }

    c_migrated.shutdown();
    c_dm.shutdown();
    host.shutdown();

    Ok(ScenarioReport {
        seed,
        scenario: SCENARIO.as_str().into(),
        checks_passed: checks,
        faults_injected: faults,
    })
}
