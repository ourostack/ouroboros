//! A paused agent answers whoever writes to it and starts nothing itself, and says itself that it
//! was paused or resumed. Each chat sense runs this with the real host and a stand-in for its chat
//! service.
#![allow(clippy::unwrap_used)]

use ouro_arc::ArcStore;
use ouro_core::exec::{CancelToken, SystemClock, Trust};
use ouro_core::telemetry::NullSink;
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::{ExternalId, FriendRecord, StaticFriends};
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::runner::{ApprovalDecision, TurnReply, TurnRequest, TurnRunner};
use ouro_sense_sdk::transport::{Connection, duplex};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const TOKEN: &str = "paused-test";
pub const WAIT: Duration = ouro_sense_sdk::testing::PATIENCE;

struct Answers;

impl TurnRunner for Answers {
    fn run(&self, turn: &TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
        let words = if turn.text.contains("just paused you") {
            "On hold now."
        } else if turn.text.contains("just resumed you") {
            "Back at it."
        } else {
            "At dock A."
        };
        TurnReply::Text(words.into())
    }
    fn resume(&self, _: &str, _: &ApprovalDecision, _: &CancelToken) -> TurnReply {
        TurnReply::Silent
    }
}

/// A host for `sense`, with a friend who is `person` to `provider`.
pub fn host(root: &Path, sense: &str, provider: &str, person: &str) -> Host {
    let mut config = HostConfig::new("testagent", MediaPolicy::new(root));
    config.settle_ms = 0;
    let transport = TransportBinding {
        transport: sense.into(),
        trust_ceiling: Trust::Friend,
    };
    config.senses = vec![SenseBinding::new(sense, TOKEN, vec![transport], true)];
    let friend = FriendRecord {
        id: "sam".into(),
        name: "Sam".into(),
        kind: None,
        admission_state: None,
        trust_level: Trust::Friend,
        external_ids: vec![ExternalId {
            provider: provider.into(),
            external_id: person.into(),
            tenant_id: None,
        }],
    };
    Host::new(HostParts {
        config,
        store: ArcStore::open_bundle(root).unwrap(),
        friends: Arc::new(StaticFriends(vec![friend])),
        runner: Arc::new(Answers),
        clock: Arc::new(SystemClock),
        telemetry: Arc::new(NullSink),
    })
}

pub fn connector(host: &Host) -> impl Fn() -> std::io::Result<Connection> + use<> {
    let host = host.clone();
    move || {
        let (sense_end, host_end) = duplex();
        let host = host.clone();
        std::thread::spawn(move || host.serve_connection(host_end));
        Ok(sense_end)
    }
}

/// `say` sends the agent a message with an id of its own. `sent` is all the service was asked
/// to do.
pub fn check(
    host: &Host,
    sense: &str,
    chat: &str,
    say: impl Fn(&str, &str),
    sent: impl Fn() -> String,
) {
    let heard = |words: &str| {
        let end = Instant::now() + WAIT;
        while !sent().contains(words) {
            assert!(Instant::now() < end, "{words:?} never came: {}", sent());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(host.wait_idle(WAIT));
    };
    let check_in = || host.send_proactive(sense, chat, "Good morning.", "check-in");

    say("101", "/pause");
    heard("On hold now.");
    say("102", "Where should we meet?");
    heard("At dock A.");
    check_in().unwrap_err();
    assert!(!sent().contains("Good morning."), "{}", sent());
    say("103", "/resume");
    heard("Back at it.");
    check_in().unwrap();
    heard("Good morning.");
}
