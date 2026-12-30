//! Who gets a turn on Teams, with the real sense, the real Ouroboros host and a fake Bot
//! Framework: someone from an allowed tenant does, even with no friend record; an outsider in
//! a chat that tenant hosts, or anyone when no tenant is named, never reaches the runner.

use crate::common::*;
use ouro_arc::{ArcStore, TurnStatus};
use ouro_core::exec::{CancelToken, SystemClock, Trust};
use ouro_core::telemetry::NullSink;
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::{ExternalId, FriendRecord, StaticFriends};
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::runner::{ApprovalDecision, TurnReply, TurnRequest, TurnRunner};
use ouro_sense_sdk::transport::{Connection, duplex};
use sense_teams::jwt::StaticKeySet;
use sense_teams::{StaticToken, TeamsConfig, TeamsSense};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(20);
const MEMBER: &str = "/v3/conversations/19%3Aconv-1%40thread.v2/members/29%3Auser-1";

/// Records the trust of every turn the host starts.
#[derive(Default)]
struct Turns(Mutex<Vec<Trust>>);

impl TurnRunner for Turns {
    fn run(&self, req: &TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
        self.0.lock().unwrap().push(req.sender.effective);
        TurnReply::Text("hello".into())
    }
    fn resume(&self, _: &str, _: &ApprovalDecision, _: &CancelToken) -> TurnReply {
        TurnReply::Silent
    }
}

/// What one message led to: the turns it started, how it was noted if it
/// started none, how many times Teams was asked who sent it, and whether they
/// got the line a stranger gets.
#[derive(Debug, PartialEq)]
struct Outcome {
    turns: Vec<Trust>,
    note: Option<&'static str>,
    lookups: usize,
    told: bool,
}

const BLOCKED: Outcome = Outcome {
    turns: vec![],
    note: Some("a stranger"),
    lookups: 1,
    told: false,
};

/// Sends one message in a `kind` conversation hosted by `tenant-1`, from `aad-user-1`, whose
/// record in that conversation is `member` (none: Teams answers 404).
fn send(allowed: &[&str], kind: &str, member: Option<Value>, known: Option<Trust>) -> Outcome {
    send_through(&[], allowed, kind, member, known)
}

/// `send`, when Teams answers the first lookups with the statuses in `outage`.
fn send_through(
    outage: &[u16],
    allowed: &[&str],
    kind: &str,
    member: Option<Value>,
    known: Option<Trust>,
) -> Outcome {
    send_with(outage, allowed, kind, member, known, false)
}

fn send_with(
    outage: &[u16],
    allowed: &[&str],
    kind: &str,
    member: Option<Value>,
    known: Option<Trust>,
    pending: bool,
) -> Outcome {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::start();
    for status in outage {
        fake.fail_next_get(*status);
    }
    if let Some(member) = member {
        fake.serve_file(MEMBER, member.to_string().as_bytes());
    }
    let mut config = HostConfig::new("testagent", MediaPolicy::new(dir.path()));
    config.outage_replay.backoff_ms = vec![50];
    config.outage_replay.tick = (!pending).then_some(Duration::from_millis(20));
    let teams = TransportBinding {
        transport: "teams".into(),
        trust_ceiling: Trust::Family,
    };
    config.senses = vec![SenseBinding::new("teams", "secret", vec![teams], true)];
    let record = |trust_level| FriendRecord {
        kind: None,
        admission_state: None,
        id: "sam".into(),
        name: "Sam".into(),
        trust_level,
        external_ids: vec![ExternalId {
            provider: "aad".into(),
            external_id: "aad-user-1".into(),
            tenant_id: None,
        }],
    };
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let turns = Arc::new(Turns::default());
    let host = Host::new(HostParts {
        config,
        store: store.clone(),
        friends: Arc::new(StaticFriends(known.map(record).into_iter().collect())),
        runner: turns.clone(),
        clock: Arc::new(SystemClock),
        telemetry: Arc::new(NullSink),
    });
    let h = host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        let h = h.clone();
        std::thread::spawn(move || h.serve_connection(host_end));
        Ok(plugin_end)
    };
    let mut cfg = TeamsConfig::new(APP_ID, "127.0.0.1:0", dir.path().join("staging"));
    cfg.allow_loopback_http = true;
    cfg.allowed_tenants = allowed.iter().map(|t| (*t).into()).collect();
    let sense = TeamsSense::start(
        cfg,
        "secret",
        Arc::new(connector),
        Arc::new(StaticKeySet::new(vec![key().jwk.clone()])),
        Arc::new(StaticToken("bot-token".into())),
        Arc::new(ouro_sense_sdk::NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(crate::patience::PATIENCE));

    let mut act = message(&fake.url, "m1", "hello there");
    act["conversation"]["conversationType"] = json!(kind);
    let answered = ureq::post(&format!(
        "http://{}/api/messages",
        sense.local_addr().unwrap()
    ))
    .set("Authorization", &bearer(&fake.url))
    .send_string(&act.to_string())
    .unwrap();
    assert_eq!(answered.status(), 200);

    let key = "teams:teams:teams:19:conv-1@thread.v2:m1";
    let end = Instant::now() + T;
    let expected = if pending {
        TurnStatus::Pending
    } else {
        TurnStatus::Completed
    };
    let settled = || {
        let turn = store.turn_attempt(key).unwrap();
        turn.is_some_and(|t| t.status == expected)
            && (!pending
                || fake
                    .requests
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|r| r.path == MEMBER))
    };
    while !settled() {
        assert!(Instant::now() < end, "the message was never settled");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(host.wait_idle(T));
    assert_eq!(store.turn_attempt(key).unwrap().unwrap().status, expected);
    let requests = fake.requests.lock().unwrap().clone();
    let noted = store.get_side_effect(&format!("stranger:{key}")).unwrap();
    let note = noted.map(|row| {
        let said = row.receipt.unwrap()["reason"].to_string();
        ["a stranger", "may belong"]
            .into_iter()
            .find(|kind| said.contains(kind))
            .unwrap_or_else(|| panic!("{said}"))
    });
    let turns = turns.0.lock().unwrap().clone();
    let posts: Vec<_> = (requests.iter())
        .filter(|r| r.path.ends_with("/activities"))
        .collect();
    let told = (posts.iter()).any(|r| r.body.to_string().contains("only talk with people I know"));
    assert_eq!(
        posts.is_empty(),
        turns.is_empty() && !told,
        "only a turn or the line for a stranger posts to the chat: {requests:?}"
    );
    assert!(!told || posts.len() == 1, "the line goes alone: {posts:?}");
    Outcome {
        turns,
        note,
        lookups: requests.iter().filter(|r| r.path == MEMBER).count(),
        told,
    }
}

fn answered_as(trust: Trust, lookups: usize) -> Outcome {
    Outcome {
        turns: vec![trust],
        note: None,
        lookups,
        told: false,
    }
}

#[test]
fn a_one_on_one_chat_in_an_allowed_tenant_needs_no_lookup() {
    let got = send(&["tenant-1"], "personal", None, None);
    assert_eq!(got, answered_as(Trust::Acquaintance, 0));
    // Nor does a record that says stranger, which is left as it is.
    let got = send(&["tenant-1"], "personal", None, Some(Trust::Stranger));
    assert_eq!(got, answered_as(Trust::Acquaintance, 0));
}

#[test]
fn a_colleague_in_a_group_chat_or_channel_is_an_acquaintance() {
    let colleague = || Some(json!({"id": "29:user-1", "tenantId": "TENANT-1", "userRole": "user"}));
    for kind in ["groupChat", "channel"] {
        let got = send(&["tenant-1"], kind, colleague(), None);
        assert_eq!(got, answered_as(Trust::Acquaintance, 1), "{kind}");
    }
}

#[test]
fn an_outsider_in_a_group_chat_an_allowed_tenant_hosts_starts_no_turn() {
    for member in [
        json!({"id": "29:user-1", "tenantId": "tenant-9", "userRole": "user"}),
        json!({"id": "29:user-1", "tenantId": "tenant-1", "userRole": "guest"}),
        json!({"id": "29:user-1", "tenantId": "tenant-1", "userRole": "anonymous"}),
        json!({"id": "29:user-1"}),
    ] {
        let got = send(&["tenant-1"], "groupChat", Some(member.clone()), None);
        assert_eq!(got, BLOCKED, "{member}");
    }
}

#[test]
fn a_failed_lookup_stays_pending_without_starting_a_turn() {
    let got = send_with(&[], &["tenant-1"], "groupChat", None, None, true);
    assert_eq!(
        got,
        Outcome {
            note: None,
            ..BLOCKED
        }
    );
}

#[test]
fn a_lookup_that_fails_in_passing_is_made_again() {
    let colleague = || Some(json!({"id": "29:user-1", "tenantId": "tenant-1", "userRole": "user"}));
    for status in [429, 503] {
        let got = send_through(&[status], &["tenant-1"], "groupChat", colleague(), None);
        assert_eq!(got, answered_as(Trust::Acquaintance, 2), "{status}");
    }
    // Even after the old attempt bound, a recovered lookup admits the colleague.
    let got = send_through(&[503; 3], &["tenant-1"], "groupChat", colleague(), None);
    assert_eq!(got, answered_as(Trust::Acquaintance, 4));
}

#[test]
fn with_no_tenant_named_teams_is_open() {
    // In a group they get the line only when they speak to the agent.
    for (kind, told) in [("personal", true), ("groupChat", false)] {
        let colleague = json!({"id": "29:user-1", "tenantId": "tenant-1", "userRole": "user"});
        let got = send(&[], kind, Some(colleague), None);
        assert_eq!(
            got,
            Outcome {
                lookups: 0,
                told,
                ..BLOCKED
            },
            "{kind}"
        );
    }
}

#[test]
fn people_with_a_record_are_answered_without_a_lookup() {
    for trust in [Trust::Friend, Trust::Family] {
        for allowed in [&["tenant-1"][..], &[]] {
            let got = send(allowed, "groupChat", None, Some(trust));
            assert_eq!(got, answered_as(trust, 0));
        }
    }
}

#[path = "../../paused-tests.rs"]
mod paused_tests;

#[test]
fn a_paused_agent_still_answers_on_teams() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::start();
    let host = paused_tests::host(dir.path(), "teams", "aad", "aad-user-1");
    let mut cfg = TeamsConfig::new(APP_ID, "127.0.0.1:0", dir.path().join("staging"));
    cfg.allow_loopback_http = true;
    cfg.allowed_tenants = vec!["tenant-1".into()];
    let sense = TeamsSense::start(
        cfg,
        paused_tests::TOKEN,
        Arc::new(paused_tests::connector(&host)),
        Arc::new(StaticKeySet::new(vec![key().jwk.clone()])),
        Arc::new(StaticToken("bot-token".into())),
        Arc::new(ouro_sense_sdk::NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(paused_tests::WAIT));
    let url = format!("http://{}/api/messages", sense.local_addr().unwrap());
    let say = |id: &str, text: &str| {
        ureq::post(&url)
            .set("Authorization", &bearer(&fake.url))
            .send_string(&message(&fake.url, id, text).to_string())
            .unwrap();
    };
    let sent = || {
        let posts = fake.posts();
        let bodies: Vec<_> = posts.iter().map(|post| post.body.to_string()).collect();
        bodies.join("\n")
    };
    paused_tests::check(&host, "teams", "19:conv-1@thread.v2", say, sent);
    sense.stop();
    host.shutdown();
}
