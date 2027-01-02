use ouro_arc::{ArcStore, BackoffPolicy};
use ouro_core::exec::Trust;
use ouro_sense_host::auth::Authenticator;
use ouro_sense_host::compose::{
    Rendered, disagrees, match_reply, may_answer, render, text_fallback,
};
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::control::{ControlIntent, classify};
use ouro_sense_host::friends::{
    BundleFriends, ExternalId, FriendDirectory, FriendRecord, StaticFriends, shared_senders,
};
use ouro_sense_host::identity::{
    BindError, GroupChat, Participant, bind, bind_in_tenant, bind_inbound, group_chat, let_in,
};
use ouro_sense_host::media::{MediaError, MediaPolicy, validate};
use ouro_sense_host::notice::{Notice, NoticeOutcome, NoticeRouter};
use ouro_sense_sdk::{AttachmentRef, Capabilities, ComposedUi, UiAction, UiFact, UiStyle};
use serde_json::json;

#[test]
fn control_phrases_are_exact_not_substrings() {
    assert_eq!(classify("/pause"), Some(ControlIntent::Pause));
    assert_eq!(classify("  Stop checking in! "), Some(ControlIntent::Pause));
    assert_eq!(classify("RESUME."), Some(ControlIntent::Resume));
    assert_eq!(classify("please don't pause the deploy"), None);
    assert_eq!(classify("resume my cv"), None);
}

fn router(dir: &std::path::Path) -> NoticeRouter {
    let cfg = HostConfig::new("a", MediaPolicy::new(dir));
    NoticeRouter::new(ArcStore::open_bundle(dir).unwrap(), &cfg)
}

fn notice(key: &str) -> Notice {
    Notice {
        channel: "dm".into(),
        dedupe_key: key.into(),
        text: "provider is down".into(),
    }
}

#[test]
fn notices_follow_the_backoff_ladder_and_pause_gates_proactive_ones() {
    let dir = tempfile::tempdir().unwrap();
    let r = router(dir.path());
    let min = 60_000u64;
    assert!(matches!(
        r.admit(&notice("k"), 0).unwrap(),
        NoticeOutcome::Sent { summarized: 0, .. }
    ));
    assert!(matches!(
        r.admit(&notice("k"), min).unwrap(),
        NoticeOutcome::Suppressed { .. }
    ));
    assert!(matches!(
        r.admit(&notice("k"), 2 * min).unwrap(),
        NoticeOutcome::Suppressed { .. }
    ));
    match r.admit(&notice("k"), 5 * min).unwrap() {
        NoticeOutcome::Sent { text, summarized } => {
            assert_eq!(summarized, 2);
            assert!(text.contains("2 similar notices held back"));
        }
        other => panic!("{other:?}"),
    }
    // Next step of the ladder is 15 minutes.
    assert!(matches!(
        r.admit(&notice("k"), 15 * min).unwrap(),
        NoticeOutcome::Suppressed { .. }
    ));
    assert!(matches!(
        r.admit(&notice("k"), 20 * min).unwrap(),
        NoticeOutcome::Sent { .. }
    ));
    r.resolve("dm", "k").unwrap();
    assert!(matches!(
        r.admit(&notice("k"), 21 * min).unwrap(),
        NoticeOutcome::Sent { summarized: 0, .. }
    ));

    r.set_paused(true, 22 * min).unwrap();
    assert_eq!(
        r.admit(&notice("other"), 23 * min).unwrap(),
        NoticeOutcome::Paused
    );
    assert!(matches!(
        r.admit_reply(&notice("other"), 23 * min).unwrap(),
        NoticeOutcome::Sent { .. }
    ));
    assert_eq!(BackoffPolicy::default().ladder_ms.len(), 4);
}

#[test]
fn backoff_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        router(dir.path()).admit(&notice("k"), 0).unwrap(),
        NoticeOutcome::Sent { .. }
    ));
    assert!(matches!(
        router(dir.path()).admit(&notice("k"), 1000).unwrap(),
        NoticeOutcome::Suppressed { .. }
    ));
}

fn card() -> ComposedUi {
    ComposedUi {
        title: "Approval needed".into(),
        body: "Run deploy".into(),
        facts: vec![UiFact {
            label: "Needs".into(),
            value: "Friend".into(),
        }],
        actions: vec![
            UiAction {
                id: "approve".into(),
                label: "Approve".into(),
                style: UiStyle::Primary,
                approval_digest: None,
            },
            UiAction {
                id: "deny".into(),
                label: "Deny".into(),
                style: UiStyle::Secondary,
                approval_digest: None,
            },
        ],
    }
}

#[test]
fn composed_ui_renders_natively_or_as_mobile_safe_text() {
    let native = Capabilities {
        composed_ui: true,
        ..Capabilities::default()
    };
    assert!(matches!(render(&card(), &native), Rendered::Native(_)));
    let Rendered::Text(t) = render(&card(), &Capabilities::default()) else {
        panic!("expected text");
    };
    assert_eq!(t, text_fallback(&card(), 1));
    assert!(t.contains("- Needs: Friend") && t.contains("Reply 2 to Deny"));
    assert!(!t.contains('|') && !t.contains('\t'), "no tables on phones");
    assert_eq!(match_reply(&card(), 1, "2.").unwrap().id, "deny");
    assert_eq!(match_reply(&card(), 1, "Approve").unwrap().id, "approve");
    assert!(match_reply(&card(), 1, "3").is_none() && match_reply(&card(), 1, "0").is_none());
    assert!(text_fallback(&card(), 3).contains("Reply 4 to Deny"));
    assert_eq!(match_reply(&card(), 3, "4").unwrap().id, "deny");
    assert!(
        match_reply(&card(), 3, "2").is_none(),
        "another card's number"
    );
    for (text, id) in [
        ("approve 3", "approve"),
        ("Deny #4.", "deny"),
        ("\"approve 3\".", "approve"),
    ] {
        assert_eq!(match_reply(&card(), 3, text).unwrap().id, id, "{text}");
        assert!(!disagrees(&card(), 3, text), "{text}");
    }
    for text in ["deny 3", "approve, 4"] {
        assert!(match_reply(&card(), 3, text).is_none(), "{text}");
        assert!(disagrees(&card(), 3, text), "{text}");
    }
    for text in [
        "approve 1",
        "approve it 3",
        "section 3",
        "approve 3 4",
        "approve 3.5",
        "approve $3",
        "approve $ 3",
        "approve 3%",
        "approve -3",
        "approve 3?",
        "$3",
    ] {
        assert!(match_reply(&card(), 3, text).is_none(), "{text}");
        assert!(!disagrees(&card(), 3, text), "{text}");
    }
}

#[test]
fn whatever_answers_a_card_with_any_number_may_be_an_answer() {
    for text in [
        "4821",
        "#4821",
        "4821.",
        "approve",
        "Deny!",
        "approve 4821",
        "deny 4821",
        "Deny #4822.",
    ] {
        assert!(may_answer(&card(), text), "{text}");
    }
    for text in [
        "",
        "where is it?",
        "room 4821",
        "approve it 4821",
        "$4821",
        "approve $4821",
        "approve 4821?",
        "4821 4822",
    ] {
        assert!(!may_answer(&card(), text), "{text}");
        for first in [1, 4820, 4821, 4822] {
            assert!(match_reply(&card(), first, text).is_none(), "{text}");
            assert!(!disagrees(&card(), first, text), "{text}");
        }
    }
}

fn binding() -> SenseBinding {
    SenseBinding::new(
        "chat",
        "tok",
        vec![TransportBinding {
            transport: "dm".into(),
            trust_ceiling: Trust::Acquaintance,
        }],
        true,
    )
}

fn teams_binding() -> SenseBinding {
    SenseBinding::new(
        "chat",
        "tok",
        vec![TransportBinding {
            transport: "teams".into(),
            trust_ceiling: Trust::Family,
        }],
        true,
    )
}

#[test]
fn teams_senders_match_migrated_aad_records_within_their_tenant() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("friends")).unwrap();
    std::fs::write(
        dir.path().join("friends/ari.json"),
        r#"{"id":"f1","name":"Ari","trustLevel":"family","externalIds":[{"provider":"aad","externalId":"oid-1","tenantId":"tenant-a"}]}"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("friends/lee.json"),
        r#"{"id":"f2","name":"Lee","trustLevel":"friend","externalIds":[{"provider":"aad","externalId":"oid-2"}]}"#,
    )
    .unwrap();
    let bundle = BundleFriends::new(dir.path());
    let fixed = StaticFriends(vec![FriendRecord {
        admission_state: None,
        kind: None,
        id: "f3".into(),
        name: "Kim".into(),
        trust_level: Trust::Friend,
        external_ids: vec![ExternalId {
            provider: "aad".into(),
            external_id: "oid-3".into(),
            tenant_id: Some("tenant-a".into()),
        }],
    }]);
    let tenant_scoped = |dir: &dyn FriendDirectory, id: &str| {
        assert!(
            dir.lookup_in_tenant("teams", id, Some("tenant-a"))
                .is_some()
        );
        assert!(
            dir.lookup_in_tenant("teams", id, Some("tenant-b"))
                .is_none()
        );
        assert!(dir.lookup_in_tenant("teams", id, None).is_none());
        assert!(dir.lookup_in_tenant("dm", id, Some("tenant-a")).is_none());
    };
    tenant_scoped(&bundle, "oid-1");
    tenant_scoped(&fixed, "oid-3");
    // A record with no stored tenant matches regardless of the reported one.
    assert!(
        bundle
            .lookup_in_tenant("teams", "oid-2", Some("tenant-z"))
            .is_some()
    );
    assert!(bundle.lookup("teams", "oid-2").is_some());
    let ari = bind_in_tenant(
        &teams_binding(),
        &bundle,
        "teams",
        "oid-1",
        Some("tenant-a"),
    )
    .unwrap();
    assert_eq!(
        (ari.friend_trust, ari.friend_id.as_deref()),
        (Trust::Family, Some("f1"))
    );
    let spoof = bind_in_tenant(
        &teams_binding(),
        &bundle,
        "teams",
        "oid-1",
        Some("tenant-b"),
    )
    .unwrap();
    assert_eq!((spoof.effective, spoof.friend_id), (Trust::Stranger, None));
}

#[test]
fn a_stranger_already_let_in_is_an_acquaintance_and_never_more() {
    let record = |id: &str, provider: &str, trust: Trust, state: Option<&str>| FriendRecord {
        kind: None,
        admission_state: state.map(Into::into),
        id: id.into(),
        name: id.into(),
        trust_level: trust,
        external_ids: vec![ExternalId {
            provider: provider.into(),
            external_id: id.into(),
            tenant_id: None,
        }],
    };
    let friends = StaticFriends(vec![
        record("stored-stranger", "aad", Trust::Stranger, None),
        record("shut-out", "aad", Trust::Stranger, Some("revoked")),
        record("pal", "aad", Trust::Friend, Some("active")),
        record("+15550100111", "imessage-handle", Trust::Family, None),
        record("+15550100222", "imessage-handle", Trust::Stranger, None),
        record(
            "+15550100333",
            "imessage-handle",
            Trust::Friend,
            Some("revoked"),
        ),
        // Two people's files have this number, one for calls and one for texts.
        record("+15550100555", "phone", Trust::Family, Some("active")),
        record(
            "+15550100555",
            "imessage-handle",
            Trust::Stranger,
            Some("revoked"),
        ),
        record("+15550100666", "voice_pstn", Trust::Family, None),
        record("+15550100777", "voice_pstn", Trust::Family, Some("revoked")),
        record("+15550100777", "imessage-handle", Trust::Family, None),
        record(
            "+15550100666",
            "imessage-handle",
            Trust::Family,
            Some("revoked"),
        ),
    ]);
    let binding = |sense: &str, transport: &str| {
        let family = TransportBinding {
            transport: transport.into(),
            trust_ceiling: Trust::Family,
        };
        SenseBinding::new(sense, "t", vec![family], true)
    };
    let bound = |sense: &str, transport: &str, from: &str, meta: serde_json::Value, vouch: bool| {
        let mut p = crate::common::inbound(transport, "c", from, "k", "hi");
        p.transport_meta = meta;
        let asked = std::cell::Cell::new(false);
        let sender = bind_inbound(&binding(sense, transport), &friends, &p, || {
            asked.set(true);
            vouch
        });
        (sender.unwrap(), asked.get())
    };
    let trust = |sense: &str, transport: &str, from: &str, meta, vouch| {
        bound(sense, transport, from, meta, vouch).0.effective
    };
    let none = || json!({});
    let admitted = || json!({"admitted": true});

    // Open: nothing says they were let in. A record that says stranger changes nothing.
    for from in ["nobody", "stored-stranger", "shut-out"] {
        assert_eq!(
            trust("teams", "teams", from, none(), false),
            Trust::Stranger
        );
    }
    // Let in, by the message's own evidence or by the sense when asked.
    for from in ["nobody", "stored-stranger"] {
        for (meta, vouch) in [(admitted(), false), (none(), true)] {
            assert_eq!(
                trust("teams", "teams", from, meta, vouch),
                Trust::Acquaintance
            );
        }
    }
    // Shut out stays out, whoever vouches.
    assert_eq!(
        trust("teams", "teams", "shut-out", admitted(), true),
        Trust::Stranger
    );
    // Someone known keeps their trust, and nobody is asked about them.
    let (pal, asked) = bound("teams", "teams", "pal", admitted(), true);
    assert_eq!((pal.effective, asked), (Trust::Friend, false));
    // The sense must say `true`, not something like it.
    let claimed = json!({"admitted": "true", "claimed_trust": "family"});
    assert_eq!(
        trust("teams", "teams", "nobody", claimed, false),
        Trust::Stranger
    );
    // A signer in the A2A peers file, and one that isn't.
    let peer = json!({"peer": true});
    assert_eq!(
        trust("a2a", "a2a", "did:key:new", peer, false),
        Trust::Acquaintance
    );
    assert_eq!(
        trust("a2a", "a2a", "did:key:new", none(), false),
        Trust::Stranger
    );
    // A call from a known friend's number is answered, but isn't taken to be them.
    let caller = bound("voice", "voice_pstn", "+15550100111", none(), false).0;
    assert_eq!(
        (caller.effective, caller.friend_id),
        (Trust::Acquaintance, None)
    );
    for from in [
        "+15550100222",
        "+15550100333",
        "+15550100444",
        "+15550100555",
        "+15550100666",
        "+15550100777",
    ] {
        assert_eq!(
            trust("voice", "voice_pstn", from, none(), false),
            Trust::Stranger
        );
    }
    // Shut out on any of a caller's files stays out, also when the agent placed the call.
    assert_eq!(
        trust("voice", "voice_pstn", "+15550100666", admitted(), true),
        Trust::Stranger
    );
    // What the agent is told of the rule changes with it: a vouch lets colleagues in on Teams.
    let told = |vouches| let_in("teams", vouches).contains("colleagues");
    for vouches in [true, false] {
        let let_in = trust("teams", "teams", "nobody", none(), vouches) != Trust::Stranger;
        assert_eq!(told(vouches), let_in);
    }
    assert!(let_in("events", false).starts_with("nobody"));
    assert!(let_in("mail", false).contains("any other address waits, a friend's included"));
}

#[test]
fn identity_comes_from_the_directory_and_the_ceiling_from_the_host() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("friends")).unwrap();
    std::fs::write(
        dir.path().join("friends/alice.json"),
        r#"{"id":"f1","name":"Alice","trustLevel":"family","externalIds":[{"provider":"dm","externalId":"a1"}]}"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("friends/broken.json"), "{nope").unwrap();
    let friends = BundleFriends::new(dir.path());
    assert_eq!(friends.lookup("dm", "a1").unwrap().name, "Alice");
    assert!(friends.lookup("dm", "zz").is_none());

    let alice = bind(&binding(), &friends, "dm", "a1").unwrap();
    assert_eq!(
        (alice.friend_trust, alice.effective),
        (Trust::Family, Trust::Acquaintance)
    );
    assert_eq!(alice.friend_id.as_deref(), Some("f1"));
    let nobody = bind(&binding(), &friends, "dm", "zz").unwrap();
    assert_eq!(
        (nobody.effective, nobody.friend_id),
        (Trust::Stranger, None)
    );
    assert!(matches!(
        bind(&binding(), &friends, "sms", "a1"),
        Err(BindError::TransportNotBound { .. })
    ));
}

/// `ouro friend link` saves `telegram-user`, as v1 did.
#[test]
fn a_friend_linked_by_ouro_is_known_on_telegram() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("friends")).unwrap();
    let record = json!({"id": "ari", "name": "Ari", "trustLevel": "family",
        "externalIds": [{"provider": "telegram-user", "externalId": "99"}]});
    std::fs::write(dir.path().join("friends/ari.json"), record.to_string()).unwrap();
    let transports = vec![TransportBinding {
        transport: "telegram".into(),
        trust_ceiling: Trust::Family,
    }];
    let binding = SenseBinding::new("telegram", "tok", transports, true);
    let friends = BundleFriends::new(dir.path());
    let known = bind(&binding, &friends, "telegram", "99").unwrap();
    assert_eq!(known.friend_id.as_deref(), Some("ari"));
    let stranger = bind(&binding, &friends, "telegram", "100").unwrap();
    assert_eq!(stranger.friend_id, None);
}

#[test]
fn migrated_v1_provider_aliases_and_tenant_scoping_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("friends")).unwrap();
    std::fs::write(
        dir.path().join("friends/owner.json"),
        serde_json::to_string(&json!({
            "id": "friend-owner",
            "name": "Owner",
            "trustLevel": "family",
            "externalIds": [
                {"provider": "aad", "externalId": "AAD-OID-OWNER-1", "tenantId": "Tenant-Alpha-1"},
                {"provider": "imessage-handle", "externalId": "+1 (555) 010-0123"},
                {"provider": "bluebubbles", "externalId": "owner@example.test"},
                {"provider": "phone", "externalId": "+15550100999"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("friends/peer.json"),
        serde_json::to_string(&json!({
            "id": "friend-peer",
            "name": "Peer",
            "trustLevel": "friend",
            "externalIds": [
                {"provider": "aad", "externalId": "aad-oid-no-tenant"},
                {"provider": "email-address", "externalId": "Peer@Example.Test"},
                {"provider": "a2a-agent", "externalId": "did:web:peer.example.test"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let bundle = BundleFriends::new(dir.path());
    let static_dir = StaticFriends(vec![
        FriendRecord {
            admission_state: None,
            kind: None,
            id: "friend-owner".into(),
            name: "Owner".into(),
            trust_level: Trust::Family,
            external_ids: vec![
                ExternalId {
                    provider: "aad".into(),
                    external_id: "AAD-OID-OWNER-1".into(),
                    tenant_id: Some("Tenant-Alpha-1".into()),
                },
                ExternalId {
                    provider: "imessage-handle".into(),
                    external_id: "+1 (555) 010-0123".into(),
                    tenant_id: None,
                },
                ExternalId {
                    provider: "bluebubbles".into(),
                    external_id: "owner@example.test".into(),
                    tenant_id: None,
                },
                ExternalId {
                    provider: "phone".into(),
                    external_id: "+15550100999".into(),
                    tenant_id: None,
                },
            ],
        },
        FriendRecord {
            admission_state: None,
            kind: None,
            id: "friend-peer".into(),
            name: "Peer".into(),
            trust_level: Trust::Friend,
            external_ids: vec![
                ExternalId {
                    provider: "aad".into(),
                    external_id: "aad-oid-no-tenant".into(),
                    tenant_id: None,
                },
                ExternalId {
                    provider: "email-address".into(),
                    external_id: "Peer@Example.Test".into(),
                    tenant_id: None,
                },
                ExternalId {
                    provider: "a2a-agent".into(),
                    external_id: "did:web:peer.example.test".into(),
                    tenant_id: None,
                },
            ],
        },
    ]);

    let multi_binding = SenseBinding::new(
        "multi",
        "tok",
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
            TransportBinding {
                transport: "voice".into(),
                trust_ceiling: Trust::Friend,
            },
            TransportBinding {
                transport: "pstn".into(),
                trust_ceiling: Trust::Acquaintance,
            },
        ],
        true,
    );
    let capped_teams_binding = SenseBinding::new(
        "teams-public",
        "tok",
        vec![TransportBinding {
            transport: "teams".into(),
            trust_ceiling: Trust::Friend,
        }],
        true,
    );

    for dir in [&bundle as &dyn FriendDirectory, &static_dir] {
        // Teams + aad with matching tenant_id (case-insensitive) -> Family
        for tenant in [Some("tenant-alpha-1"), Some("TENANT-ALPHA-1")] {
            let ok =
                bind_in_tenant(&multi_binding, dir, "teams", "aad-oid-owner-1", tenant).unwrap();
            assert_eq!(
                (ok.friend_trust, ok.effective, ok.friend_id.as_deref()),
                (Trust::Family, Trust::Family, Some("friend-owner"))
            );
            // Still strictly capped by host ceiling.
            let capped = bind_in_tenant(
                &capped_teams_binding,
                dir,
                "teams",
                "aad-oid-owner-1",
                tenant,
            )
            .unwrap();
            assert_eq!(
                (capped.friend_trust, capped.effective),
                (Trust::Family, Trust::Friend)
            );
        }

        // Teams + aad with wrong or missing tenant_id -> fails closed to Stranger.
        for bad_tenant in [Some("tenant-other"), Some(""), Some("   "), None] {
            let denied =
                bind_in_tenant(&multi_binding, dir, "teams", "aad-oid-owner-1", bad_tenant)
                    .unwrap();
            assert_eq!(
                (denied.friend_trust, denied.effective, denied.friend_id),
                (Trust::Stranger, Trust::Stranger, None)
            );
        }
        assert!(dir.lookup("teams", "aad-oid-owner-1").is_none());

        // Teams + aad with no tenant_id on record matches even without tenant meta.
        let no_tenant =
            bind_in_tenant(&multi_binding, dir, "teams", "aad-oid-no-tenant", None).unwrap();
        assert_eq!(no_tenant.effective, Trust::Friend);

        // iMessage + imessage-handle (E.164 & 10-digit US normalization) & bluebubbles email -> Family
        for handle in [
            "+15550100123",
            "555-010-0123",
            " 15550100123 ",
            "OWNER@example.test",
        ] {
            let ok = bind_in_tenant(&multi_binding, dir, "imessage", handle, None).unwrap();
            assert_eq!(
                (ok.friend_trust, ok.effective, ok.friend_id.as_deref()),
                (Trust::Family, Trust::Family, Some("friend-owner")),
                "imessage handle {handle:?}"
            );
        }

        // Mail + email-address (case-insensitive trim) -> Friend
        let mail_ok =
            bind_in_tenant(&multi_binding, dir, "mail", "  peer@example.test ", None).unwrap();
        assert_eq!(
            (mail_ok.friend_trust, mail_ok.effective),
            (Trust::Friend, Trust::Friend)
        );

        // A2A + a2a-agent (exact DID match; wrong case fails closed) -> Friend
        let a2a_ok = bind_in_tenant(
            &multi_binding,
            dir,
            "a2a",
            "did:web:peer.example.test",
            None,
        )
        .unwrap();
        assert_eq!(a2a_ok.effective, Trust::Friend);
        let a2a_bad_case = bind_in_tenant(
            &multi_binding,
            dir,
            "a2a",
            "DID:WEB:peer.example.test",
            None,
        )
        .unwrap();
        assert_eq!(a2a_bad_case.effective, Trust::Stranger);

        // Voice / PSTN + phone -> resolves Family, capped by host ceiling
        let voice_ok = bind_in_tenant(&multi_binding, dir, "voice", "555-010-0999", None).unwrap();
        assert_eq!(
            (voice_ok.friend_trust, voice_ok.effective),
            (Trust::Family, Trust::Friend)
        );
        let pstn_ok = bind_in_tenant(&multi_binding, dir, "pstn", "+15550100999", None).unwrap();
        assert_eq!(
            (pstn_ok.friend_trust, pstn_ok.effective),
            (Trust::Family, Trust::Acquaintance)
        );

        // Cross-transport confusion MUST fail closed to Stranger!
        let cross_imsg_on_teams = bind_in_tenant(
            &multi_binding,
            dir,
            "teams",
            "+15550100123",
            Some("tenant-alpha-1"),
        )
        .unwrap();
        assert_eq!(cross_imsg_on_teams.effective, Trust::Stranger);

        let cross_aad_on_imsg = bind_in_tenant(
            &multi_binding,
            dir,
            "imessage",
            "aad-oid-owner-1",
            Some("tenant-alpha-1"),
        )
        .unwrap();
        assert_eq!(cross_aad_on_imsg.effective, Trust::Stranger);

        let cross_email_on_teams =
            bind_in_tenant(&multi_binding, dir, "teams", "peer@example.test", None).unwrap();
        assert_eq!(cross_email_on_teams.effective, Trust::Stranger);

        let cross_a2a_on_mail = bind_in_tenant(
            &multi_binding,
            dir,
            "mail",
            "did:web:peer.example.test",
            None,
        )
        .unwrap();
        assert_eq!(cross_a2a_on_mail.effective, Trust::Stranger);
    }
}

#[test]
fn only_the_right_token_for_the_right_sense_authenticates() {
    let mut cfg = HostConfig::new("a", MediaPolicy::new(std::path::Path::new("/nonexistent")));
    cfg.senses = vec![binding()];
    let auth = Authenticator::from_config(&cfg);
    assert!(auth.verify("chat", "tok"));
    assert!(!auth.verify("chat", "tok2"));
    assert!(!auth.verify("ghost", "tok"));
    assert!(
        !cfg.senses[0].token_sha256.contains("tok"),
        "only a digest is held"
    );
}

fn staged(dir: &std::path::Path, name: &str, bytes: &[u8]) -> String {
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    p.to_string_lossy().into()
}

fn att(handle: &str, mime: &str, path: String) -> AttachmentRef {
    AttachmentRef {
        handle: handle.into(),
        mime: mime.into(),
        bytes: 10,
        name: Some("f".into()),
        path: Some(path),
    }
}

#[test]
fn media_validation_checks_handle_content_and_location() {
    let dir = tempfile::tempdir().unwrap();
    let mut policy = MediaPolicy::new(dir.path());
    policy.max_bytes = 100;
    policy.max_vlm_bytes = 50;
    let jpeg = staged(dir.path(), "a.jpg", &[0xFF, 0xD8, 0xFF, 0xE0, 0, 0]);
    let ok = validate(
        &policy,
        "dm",
        &att("attachment:dm:1", "IMAGE/JPEG", jpeg.clone()),
    )
    .unwrap();
    assert!(ok.vlm_safe && ok.describe().contains("attachment:dm:1"));
    assert!(
        ok.describe().contains(" at "),
        "the agent is told where the file is"
    );

    let big = staged(
        dir.path(),
        "b.jpg",
        &[&[0xFF, 0xD8, 0xFF][..], &[0u8; 77][..]].concat(),
    );
    let mut a = att("attachment:dm:2", "image/jpeg", big);
    a.bytes = 80;
    let m = validate(&policy, "dm", &a).unwrap();
    assert!(!m.vlm_safe);
    // A received file is never refused for its size or type: a long phone video still arrives.
    a.bytes = 500;
    a.mime = "video/quicktime".into();
    assert!(validate(&policy, "dm", &a).is_ok());

    assert!(matches!(
        validate(
            &policy,
            "dm",
            &att("file:///etc/passwd", "image/jpeg", jpeg.clone())
        ),
        Err(MediaError::BadHandle(_))
    ));
    assert!(matches!(
        validate(
            &policy,
            "dm",
            &att("attachment:sms:1", "image/jpeg", jpeg.clone())
        ),
        Err(MediaError::WrongSource { .. })
    ));
    let fake = staged(dir.path(), "c.png", b"MZ not a png at all");
    assert!(matches!(
        validate(&policy, "dm", &att("attachment:dm:3", "image/png", fake)),
        Err(MediaError::ContentMismatch(_))
    ));
    let traversal = format!("{}/../{}", dir.path().display(), "escape.jpg");
    assert!(
        validate(
            &policy,
            "dm",
            &att("attachment:dm:4", "image/jpeg", traversal)
        )
        .is_err()
    );
}

#[test]
fn a_file_staged_under_any_configured_root_is_accepted() {
    let bundle = tempfile::tempdir().unwrap();
    let state = bundle.path().join("state");
    // The primary root was never created; the sense stages under its own state folder.
    let mut policy = MediaPolicy::new(&state.join("media"));
    policy.extra_staging_roots.push(state.join("senses"));
    let staging = state.join("senses").join("imessage-staging");
    std::fs::create_dir_all(&staging).unwrap();
    let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0, 0];
    let shot = staged(&staging, "shot.jpg", &jpeg);
    let ok = validate(
        &policy,
        "imessage",
        &att("attachment:imessage:1", "image/jpeg", shot),
    )
    .unwrap();
    assert!(ok.vlm_safe);

    let missing = staging.join("gone.jpg").to_string_lossy().into_owned();
    assert!(matches!(
        validate(
            &policy,
            "imessage",
            &att("attachment:imessage:2", "image/jpeg", missing)
        ),
        Err(MediaError::Unreadable(_))
    ));
    let elsewhere = tempfile::tempdir().unwrap();
    let stray = staged(elsewhere.path(), "x.jpg", &jpeg);
    assert_eq!(
        validate(
            &policy,
            "imessage",
            &att("attachment:imessage:3", "image/jpeg", stray.clone())
        ),
        Err(MediaError::OutsideStaging)
    );
    // With no configured root on disk there is nothing a file could be staged under.
    let nowhere = MediaPolicy::new(&bundle.path().join("missing"));
    let refused = validate(
        &nowhere,
        "imessage",
        &att("attachment:imessage:4", "image/jpeg", stray),
    );
    assert_eq!(
        refused,
        Err(MediaError::Unreadable("no staging root exists".into()))
    );
}

#[test]
fn group_chat_resolves_participants_through_bundle_friends() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("friends")).unwrap();
    std::fs::write(
        dir.path().join("friends/ari.json"),
        r#"{"id":"ari","name":"Ari","trustLevel":"family","externalIds":[{"provider":"imessage","externalId":"(555) 010-0289"}]}"#,
    )
    .unwrap();
    let friends = BundleFriends::new(dir.path());
    let meta = json!({
        "is_group": true,
        "chat_name": "  Trip  ",
        "participants": ["+15550100289", "+15550102204", " ", "+15550102204", 7],
    });
    let group = group_chat(&friends, "imessage", None, &meta).unwrap();
    assert_eq!(
        group,
        GroupChat {
            name: Some("Trip".into()),
            participants: vec![
                Participant {
                    saved: None,
                    handle: "+15550100289".into(),
                    friend: Some(("Ari".into(), "ari".into())),
                },
                Participant {
                    saved: None,
                    handle: "+15550102204".into(),
                    friend: None,
                },
            ],
        }
    );
    let labels: Vec<_> = group.participants.iter().map(Participant::label).collect();
    assert_eq!(labels, ["Ari (friend_id: ari)", "+15550102204"]);
    // Handles only match within their own transport.
    let other = group_chat(&friends, "teams", None, &meta).unwrap();
    assert!(other.participants.iter().all(|p| p.friend.is_none()));
    // A one-to-one chat, or a sense that says nothing, has no group.
    assert_eq!(
        group_chat(&friends, "imessage", None, &json!({"is_group": false})),
        None
    );
    assert_eq!(group_chat(&friends, "imessage", None, &json!({})), None);
    for (transport, meta) in [
        ("telegram", json!({"chat_type":"supergroup"})),
        ("teams", json!({"conversation_type":"groupChat"})),
    ] {
        assert!(group_chat(&friends, transport, None, &meta).is_some());
        assert!(group_chat(&friends, "imessage", None, &meta).is_none());
    }
    assert_eq!(
        group_chat(&friends, "imessage", None, &json!({"is_group": true})),
        Some(GroupChat::default())
    );
}

#[test]
fn the_owner_is_the_one_family_human_with_a_local_id() {
    let dir = tempfile::tempdir().unwrap();
    let friends_dir = dir.path().join("friends");
    std::fs::create_dir_all(&friends_dir).unwrap();
    let write = |file: &str, v: serde_json::Value| {
        std::fs::write(friends_dir.join(file), serde_json::to_vec(&v).unwrap()).unwrap();
    };
    let record = |id: &str, kind: &str, trust: &str, providers: &[&str]| {
        serde_json::json!({
            "id": id,
            "name": id,
            "kind": kind,
            "trustLevel": trust,
            "externalIds": providers
                .iter()
                .map(|p| serde_json::json!({"provider": p, "externalId": format!("{id}-{p}")}))
                .collect::<Vec<_>>(),
        })
    };
    let bundle = BundleFriends::new(dir.path());
    assert_eq!(bundle.owner(), None, "no records, no owner");

    write(
        "a.json",
        record("owner", "human", "family", &["local", "imessage-handle"]),
    );
    write(
        "b.json",
        record("sibling", "human", "family", &["imessage-handle"]),
    );
    write("c.json", record("peer", "agent", "family", &["local"]));
    write("d.json", record("pal", "human", "friend", &["local"]));
    write("e.json", serde_json::json!("not a record"));
    std::fs::write(friends_dir.join("notes.txt"), "ignored").unwrap();
    assert_eq!(bundle.owner().map(|f| f.id), Some("owner".into()));
    assert_eq!(bundle.records().len(), 4);

    write("f.json", record("other", "human", "family", &["local"]));
    assert_eq!(bundle.owner(), None, "two possible owners means no owner");
}

/// Two copies of an agent each changed Pat, and git kept both records, one a line.
#[test]
fn a_friend_two_copies_changed_is_one_person_with_the_lower_access() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("friends")).unwrap();
    let merged = include_str!("../../ouro-core/tests/fixtures/merged-friend.jsonl");
    std::fs::write(dir.path().join("friends/pat.json"), merged).unwrap();
    let friends = BundleFriends::new(dir.path());
    let records = friends.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].name, "Pat");
    assert_eq!(records[0].trust_level, Trust::Stranger);
    assert!(records[0].revoked());
    assert!(friends.lookup("github", "old").is_none());
}

#[test]
fn a_sender_two_friend_files_claim_gets_the_lowest_access_whatever_the_files_are_called() {
    let family = r#"{"id":"max","name":"Max","trustLevel":"family","admissionState":"active","externalIds":[{"provider":"imessage-handle","externalId":"+1 555 010 0004"}]}"#;
    let revoked = r#"{"id":"noa","name":"Noa","trustLevel":"stranger","admissionState":"revoked","externalIds":[{"provider":"imessage","externalId":"+15550100004"}]}"#;
    // Trust left high on a record that was shut out gives nothing either.
    let revoked_high = revoked.replace("stranger", "family");
    let acquaintance = revoked
        .replace("stranger", "acquaintance")
        .replace("revoked", "active");
    for (other, trust) in [
        (revoked, Trust::Stranger),
        (&revoked_high, Trust::Stranger),
        (&acquaintance, Trust::Acquaintance),
    ] {
        for (first, second) in [(family, other), (other, family)] {
            let dir = tempfile::tempdir().unwrap();
            let friends = dir.path().join("friends");
            std::fs::create_dir_all(&friends).unwrap();
            std::fs::write(friends.join("a.json"), first).unwrap();
            std::fs::write(friends.join("z.json"), second).unwrap();
            let found = BundleFriends::new(dir.path())
                .lookup("imessage", "+15550100004")
                .unwrap();
            assert_eq!((found.id.as_str(), found.trust_level), ("noa", trust));
        }
    }
}

/// The first engine made a record from a group's member list. Beside another file with the number it
/// gives the lower access, an acquaintance's, and hides nobody whom the other file vouches for.
#[test]
fn a_record_from_a_group_lowers_a_friends_access_but_makes_no_stranger_of_them() {
    let file = |id: &str, provider: &str, trust, state: Option<&str>, group: bool| {
        let id_of = |external_id: &str| ExternalId {
            provider: provider.into(),
            external_id: external_id.into(),
            tenant_id: None,
        };
        let mut external_ids = vec![id_of("+15550100004")];
        external_ids.extend(group.then(|| id_of("group:any;+;g1")));
        FriendRecord {
            kind: None,
            admission_state: state.map(Into::into),
            id: id.into(),
            name: id.into(),
            trust_level: trust,
            external_ids,
        }
    };
    let grouped = || {
        file(
            "grouped",
            "imessage-handle",
            Trust::Acquaintance,
            None,
            true,
        )
    };
    let other = |provider, trust, state| file("other", provider, trust, state, false);
    let trust = |transport: &str, files: Vec<FriendRecord>| {
        let family = TransportBinding {
            transport: transport.into(),
            trust_ceiling: Trust::Family,
        };
        let binding = SenseBinding::new("s", "t", vec![family], true);
        let p = crate::common::inbound(transport, "c", "+15550100004", "k", "hi");
        let trusts = [files.clone(), files.into_iter().rev().collect()].map(|files| {
            let sender = bind_inbound(&binding, &StaticFriends(files), &p, || false);
            sender.unwrap().effective
        });
        assert_eq!(trusts[0], trusts[1], "whichever file comes first");
        trusts[0]
    };
    for (transport, provider) in [("imessage", "imessage-handle"), ("voice_pstn", "phone")] {
        assert_eq!(trust(transport, vec![grouped()]), Trust::Stranger);
        for (vouched, state, expected) in [
            (Trust::Friend, Some("active"), Trust::Acquaintance),
            (Trust::Friend, None, Trust::Acquaintance),
            (Trust::Stranger, None, Trust::Stranger),
            (Trust::Family, Some("revoked"), Trust::Stranger),
        ] {
            let files = vec![grouped(), other(provider, vouched, state)];
            let found = trust(transport, files);
            assert_eq!(found, expected, "{transport} {vouched:?} {state:?}");
        }
    }
    assert_eq!(
        trust("imessage", vec![grouped(), grouped()]),
        Trust::Stranger
    );
}

/// An address or a key in two files is one sender on every channel, and a group they are in isn't.
#[test]
fn two_friends_share_a_sender_when_the_id_is_one_persons() {
    let with = |provider: &str, id: &str| FriendRecord {
        kind: None,
        admission_state: None,
        id: "f".into(),
        name: "F".into(),
        trust_level: Trust::Friend,
        external_ids: vec![ExternalId {
            provider: provider.into(),
            external_id: id.into(),
            tenant_id: None,
        }],
    };
    for (provider, id, kind) in [
        ("aad", "0f8fad5b-d9cb-469f-a165-70867728950e", Some("teams")),
        ("teams", "29:1abc-DEF_g", Some("teams")),
        ("teams", "19:abc@thread.v2", None),
        ("imessage-handle", "Pat@Example.com", Some("imessage")),
        // Banks and shops write from short numbers.
        ("imessage-handle", "72345", Some("imessage")),
        ("imessage-handle", "book club, 555", None),
        ("email-address", "pat@example.com", Some("mail")),
        ("a2a-agent", "did:key:z6MkExample", Some("a2a")),
        ("telegram-user", "123456789", Some("telegram")),
        ("telegram-user", "-1001234567890", None),
    ] {
        let kinds = shared_senders(&with(provider, id), &with(provider, id));
        assert_eq!(kinds.first().map(String::as_str), kind, "{provider} {id}");
        assert!(kinds.len() <= 1, "{provider} {id}: {kinds:?}");
    }
}
