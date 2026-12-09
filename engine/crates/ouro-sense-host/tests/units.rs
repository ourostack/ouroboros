#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use ouro_arc::{ArcStore, BackoffPolicy};
use ouro_core::exec::Trust;
use ouro_sense_host::auth::Authenticator;
use ouro_sense_host::compose::{Rendered, match_reply, render, text_fallback};
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::control::{ControlIntent, classify};
use ouro_sense_host::friends::{
    BundleFriends, ExternalId, FriendDirectory, FriendRecord, StaticFriends,
};
use ouro_sense_host::identity::{BindError, bind, bind_in_tenant};
use ouro_sense_host::media::{MediaError, MediaPolicy, validate};
use ouro_sense_host::notice::{Notice, NoticeOutcome, NoticeRouter};
use ouro_sense_sdk::{AttachmentRef, Capabilities, ComposedUi, UiAction, UiFact, UiStyle};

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
    assert_eq!(t, text_fallback(&card()));
    assert!(t.contains("- Needs: Friend") && t.contains("Reply 2 to Deny"));
    assert!(!t.contains('|') && !t.contains('\t'), "no tables on phones");
    assert_eq!(match_reply(&card(), "2.").unwrap().id, "deny");
    assert_eq!(match_reply(&card(), "Approve").unwrap().id, "approve");
    assert!(match_reply(&card(), "3").is_none() && match_reply(&card(), "0").is_none());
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
fn media_validation_checks_handle_size_content_and_location() {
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
    assert!(!ok.describe().contains(&jpeg));

    let big = staged(
        dir.path(),
        "b.jpg",
        &[&[0xFF, 0xD8, 0xFF][..], &[0u8; 77][..]].concat(),
    );
    let mut a = att("attachment:dm:2", "image/jpeg", big);
    a.bytes = 80;
    let m = validate(&policy, "dm", &a).unwrap();
    assert!(!m.vlm_safe && m.describe().contains("not viewable as-is"));
    a.bytes = 500;
    assert!(matches!(
        validate(&policy, "dm", &a),
        Err(MediaError::TooLarge { .. })
    ));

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
