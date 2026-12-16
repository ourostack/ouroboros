#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Owner-machine execution is a capability the bundle grants, separate from relationship trust:
//! only the enrolled owner's turns (Family) ever receive it.

use ouro_core::Trust;
use ouro_core::policy::OwnerExecution;

const EVERY_TRUST: [Trust; 4] = [
    Trust::Stranger,
    Trust::Acquaintance,
    Trust::Friend,
    Trust::Family,
];

fn single_grants() -> [OwnerExecution; 4] {
    [
        OwnerExecution {
            process_list: true,
            ..OwnerExecution::SANDBOXED
        },
        OwnerExecution {
            inherit_path: true,
            ..OwnerExecution::SANDBOXED
        },
        OwnerExecution {
            unrestricted_read: true,
            ..OwnerExecution::SANDBOXED
        },
        OwnerExecution {
            keychain: true,
            ..OwnerExecution::SANDBOXED
        },
    ]
}

#[test]
fn the_default_grants_nothing() {
    assert_eq!(OwnerExecution::default(), OwnerExecution::SANDBOXED);
    assert!(OwnerExecution::SANDBOXED.is_sandboxed());
    let s = OwnerExecution::SANDBOXED;
    assert!(!s.process_list && !s.inherit_path && !s.unrestricted_read && !s.keychain);
    let f = OwnerExecution::FULL;
    assert!(f.process_list && f.inherit_path && f.unrestricted_read && f.keychain);
    for grant in single_grants() {
        assert!(!grant.is_sandboxed(), "{grant:?}");
    }
}

#[test]
fn only_family_receives_the_bundle_grant() {
    for grant in single_grants().into_iter().chain([OwnerExecution::FULL]) {
        for trust in EVERY_TRUST {
            let received = grant.for_trust(trust);
            if trust == Trust::Family {
                assert_eq!(received, grant, "Family keeps the grant");
            } else {
                assert!(
                    received.is_sandboxed(),
                    "{trust:?} must stay in the strict sandbox, got {received:?}"
                );
            }
        }
    }
}

#[test]
fn family_trust_alone_grants_nothing() {
    // Relationship trust never implies the capability: without the bundle's grant, the owner's
    // own turns stay in the strict sandbox too.
    for trust in EVERY_TRUST {
        assert!(OwnerExecution::SANDBOXED.for_trust(trust).is_sandboxed());
    }
}

#[test]
fn missing_fields_read_back_as_off() {
    let partial: OwnerExecution = serde_json::from_str(r#"{"inherit_path": true}"#).unwrap();
    assert_eq!(
        partial,
        OwnerExecution {
            inherit_path: true,
            ..OwnerExecution::SANDBOXED
        }
    );
    let empty: OwnerExecution = serde_json::from_str("{}").unwrap();
    assert!(empty.is_sandboxed());
    let text = serde_json::to_string(&OwnerExecution::FULL).unwrap();
    assert_eq!(
        serde_json::from_str::<OwnerExecution>(&text).unwrap(),
        OwnerExecution::FULL
    );
}
