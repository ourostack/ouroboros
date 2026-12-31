//! Health of `sense-a2a`, as its loopback `GET /health` reports it.
//!
//! Answers "why is no other agent getting through?" on one local URL: whether the sense is
//! linked to the daemon, how many peers it can reply to, whether its sends are failing in a
//! row, when a peer's message last reached the agent, and how many requests it turned away,
//! with the last one's status, path and reason. The report holds counts, times and the
//! sense's own reason codes only: never a key, a token, an envelope or a message.
//!
//! The same counters reach the daemon as the sense's Sense Protocol health
//! ([`A2AHealthReport::protocol_health`]), so `sense_status` and the agent's next turn show when
//! other agents can't reach it or aren't hearing from it.

use crate::relay::RelayError;
use ouro_sense_sdk::{HealthPublisher, HealthStatus, SenseClient};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Failed sends in a row before `GET /health` answers `503`: one blip stays `200`, a run of
/// failures does not.
pub const UNHEALTHY_CONSECUTIVE_FAILURES: u32 = 2;

/// Refusals a real peer met: a signed message sealed to this agent that failed its binding or
/// freshness check, or one the daemon couldn't take. Junk, bad signatures and rate limits can come
/// from anyone, so they are counted for `/health` but don't put the sense in `error`.
// Backpressure is counted, but only the live host and credit window know when it clears.
const PEER_FAILURES: [&str; 4] = [
    "binding_or_freshness_rejected",
    crate::server::FROM_THE_FUTURE,
    "host_unavailable",
    crate::server::HOST_UNCONFIRMED,
];

/// Tries of the relay in a row that must fail before it isn't answering. Lane
/// messages-without-a-direct-route chose three, so about 30 s, on 2026-12-24: one lost request is
/// a blip. A guess, not measured.
const RELAY_SILENT_AFTER: u32 = 3;

/// The longest path a rejection keeps; a longer one is cut short with `...`.
const MAX_PATH_CHARS: usize = 128;
/// A path segment this long, made only of token characters, is treated as a credential.
const OPAQUE_SEGMENT_CHARS: usize = 32;
const REDACTED: &str = "[REDACTED]";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A delivery (a `POST`) the sense turned away: its status, its path with the query dropped
/// and secrets scrubbed, and the sense's own reason code, such as `invalid_signature`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestRejection {
    pub status: u16,
    pub path: String,
    pub reason: String,
    pub at_ms: u64,
}

/// The relay this sense collects its messages from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayReport {
    pub url: String,
    pub last_ok_ms: Option<u64>,
    /// Tries since then that failed, and why the latest did.
    pub failures: u32,
    pub problem: Option<String>,
    /// The relay answered that it doesn't know this agent.
    pub unregistered: bool,
}

/// The `GET /health` body. `ok` holds only when the sense is linked to the daemon and its
/// sends are not failing in a row, since either one leaves other agents unanswered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct A2AHealthReport {
    pub ok: bool,
    /// The Sense Protocol link to the daemon is up.
    pub connected: bool,
    /// Peers the sense can send to: the peers file plus any registered since it started.
    pub registered_peers: usize,
    pub consecutive_send_failures: u32,
    pub last_success_ms: Option<u64>,
    pub last_failure_ms: Option<u64>,
    /// When a peer's verified message was last handed to the daemon.
    pub last_inbound_ms: Option<u64>,
    /// Deliveries refused since the sense started.
    pub rejected_requests: u64,
    pub last_rejection: Option<RequestRejection>,
    /// The latest refusal a real peer met ([`PEER_FAILURES`]).
    #[serde(default)]
    pub last_peer_failure: Option<RequestRejection>,
    #[serde(default)]
    pub relay: Option<RelayReport>,
    /// How the latest message to or from each peer went, `direct` or `relay`, by its name.
    #[serde(default)]
    pub routes: BTreeMap<String, String>,
}

impl A2AHealthReport {
    /// What the daemon is told: `error`, saying why, while sends to other agents fail in a row
    /// or a real peer's delivery was refused after the last one that got through, or the relay
    /// doesn't work; `running` otherwise, naming the relay and the peers' routes when there is one.
    pub fn protocol_health(&self) -> (HealthStatus, Option<String>) {
        if self.consecutive_send_failures >= UNHEALTHY_CONSECUTIVE_FAILURES {
            return (
                HealthStatus::Error,
                Some(format!(
                    "{} sends to other agents failed in a row, so they aren't hearing from you",
                    self.consecutive_send_failures
                )),
            );
        }
        if let Some(r) = &self.last_peer_failure
            && self.last_inbound_ms.is_none_or(|t| t < r.at_ms)
        {
            return (
                HealthStatus::Error,
                Some(format!(
                    "the latest delivery from another agent was refused ({} {}), so they can't \
                     reach you",
                    r.status, r.reason
                )),
            );
        }
        let Some(relay) = &self.relay else {
            return (HealthStatus::Running, None);
        };
        let url = &relay.url;
        if relay.unregistered {
            return (
                HealthStatus::Error,
                Some(format!(
                    "the relay at {url} doesn't know this agent, so agents with no direct route \
                     can't reach you. Register with a new invite: sense-a2a join-relay {url} \
                     --bundle <this agent's bundle>"
                )),
            );
        }
        if relay.failures >= RELAY_SILENT_AFTER {
            return (
                HealthStatus::Error,
                Some(format!(
                    "the relay at {url} isn't answering ({}), so agents with no direct route \
                     can't reach you",
                    relay.problem.as_deref().unwrap_or("no reason given")
                )),
            );
        }
        let by = |route: &str| {
            let on_it = self.routes.iter().filter(|(_, r)| *r == route);
            on_it.map(|(name, _)| name.as_str()).collect::<Vec<_>>()
        };
        let mut said = format!("collecting from the relay at {url}");
        for (names, how) in [(by("relay"), "through it"), (by("direct"), "directly")] {
            if !names.is_empty() {
                said += &format!("; {} last talked {how}", names.join(", "));
            }
        }
        (HealthStatus::Running, Some(said))
    }
}

#[derive(Debug, Default)]
struct State {
    registered_peers: usize,
    consecutive_send_failures: u32,
    last_success_ms: Option<u64>,
    last_failure_ms: Option<u64>,
    last_inbound_ms: Option<u64>,
    rejected_requests: u64,
    last_rejection: Option<RequestRejection>,
    last_peer_failure: Option<RequestRejection>,
    relay: Option<RelayReport>,
    routes: BTreeMap<String, String>,
    secrets: Vec<String>,
}

/// Thread-safe counters behind `GET /health`.
#[derive(Debug, Default)]
pub struct A2AHealth {
    state: Mutex<State>,
    publisher: HealthPublisher,
}

impl A2AHealth {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a secret (the sense token) so a rejected request's path never repeats it.
    pub fn register_secret(&self, secret: &str) {
        let secret = secret.trim();
        if secret.is_empty() {
            return;
        }
        let mut s = lock(&self.state);
        if !s.secrets.iter().any(|known| known == secret) {
            s.secrets.push(secret.to_string());
        }
    }

    /// From now on, tells the daemon over `client` when this sense goes into `error` and when it
    /// comes out ([`A2AHealthReport::protocol_health`]).
    pub fn publish_to(&self, client: &Arc<SenseClient>) {
        self.publisher.attach(client);
    }

    fn publish(&self) {
        self.publisher
            .publish_health(|| report_of(&lock(&self.state), true).protocol_health());
    }

    pub fn set_registered_peers(&self, count: usize) {
        lock(&self.state).registered_peers = count;
    }

    /// The relay at `url` was read, or failed with `problem`.
    pub fn record_relay(&self, url: &str, now_ms: u64, problem: Option<RelayError>) {
        {
            let mut s = lock(&self.state);
            let before = s.relay.take();
            s.relay = Some(match problem {
                None => RelayReport {
                    url: url.into(),
                    last_ok_ms: Some(now_ms),
                    failures: 0,
                    problem: None,
                    unregistered: false,
                },
                Some(e) => RelayReport {
                    url: url.into(),
                    last_ok_ms: before.as_ref().and_then(|b| b.last_ok_ms),
                    failures: before.map_or(0, |b| b.failures).saturating_add(1),
                    unregistered: e.status == Some(401),
                    problem: Some(e.why),
                },
            });
        }
        self.publish();
    }

    /// The latest message to or from the peer `name` went by `route`.
    pub fn record_route(&self, name: &str, route: &'static str) {
        lock(&self.state).routes.insert(name.into(), route.into());
    }

    /// A message reached its peer, directly or through the relay.
    pub fn record_send_ok(&self, now_ms: u64) {
        {
            let mut s = lock(&self.state);
            s.consecutive_send_failures = 0;
            s.last_success_ms = Some(now_ms);
        }
        self.publish();
    }

    /// A message did not reach its peer: unknown, refused, or not reached at all.
    pub fn record_send_failure(&self, now_ms: u64) {
        {
            let mut s = lock(&self.state);
            s.consecutive_send_failures = s.consecutive_send_failures.saturating_add(1);
            s.last_failure_ms = Some(now_ms);
        }
        self.publish();
    }

    /// A verified message from `peer` was handed to the daemon, having come by `route`.
    pub fn record_inbound(&self, now_ms: u64, peer: &str, route: &'static str) {
        self.record_route(peer, route);
        lock(&self.state).last_inbound_ms = Some(now_ms);
        self.publish();
    }

    /// Counts a refused delivery and keeps it as the last one, its path scrubbed; returns
    /// what was kept. `reason` is one of the sense's own codes, never text from the request.
    pub fn record_rejection(
        &self,
        now_ms: u64,
        status: u16,
        path: &str,
        reason: &'static str,
    ) -> RequestRejection {
        let rejection = {
            let mut s = lock(&self.state);
            let rejection = RequestRejection {
                status,
                path: scrub_path(path, &s.secrets),
                reason: reason.to_string(),
                at_ms: now_ms,
            };
            s.rejected_requests = s.rejected_requests.saturating_add(1);
            s.last_rejection = Some(rejection.clone());
            if PEER_FAILURES.contains(&reason) {
                s.last_peer_failure = Some(rejection.clone());
            }
            rejection
        };
        self.publish();
        rejection
    }

    /// The report `GET /health` serves, given whether the link to the daemon is up now.
    pub fn report(&self, connected: bool) -> A2AHealthReport {
        report_of(&lock(&self.state), connected)
    }
}

fn report_of(s: &State, connected: bool) -> A2AHealthReport {
    A2AHealthReport {
        ok: connected && s.consecutive_send_failures < UNHEALTHY_CONSECUTIVE_FAILURES,
        connected,
        registered_peers: s.registered_peers,
        consecutive_send_failures: s.consecutive_send_failures,
        last_success_ms: s.last_success_ms,
        last_failure_ms: s.last_failure_ms,
        last_inbound_ms: s.last_inbound_ms,
        rejected_requests: s.rejected_requests,
        last_rejection: s.last_rejection.clone(),
        last_peer_failure: s.last_peer_failure.clone(),
        relay: s.relay.clone(),
        routes: s.routes.clone(),
    }
}

/// A request path fit to report: query and fragment dropped, registered secrets and opaque
/// token-like segments replaced, non-printable characters masked, and the length bounded.
fn scrub_path(raw: &str, secrets: &[String]) -> String {
    let mut path = raw.split(['?', '#']).next().unwrap_or_default().to_string();
    for secret in secrets {
        path = path.replace(secret.as_str(), REDACTED);
    }
    let path: String = path
        .split('/')
        .map(|segment| {
            if looks_opaque(segment) {
                REDACTED.to_string()
            } else {
                segment
                    .chars()
                    .map(|c| if c.is_ascii_graphic() { c } else { '?' })
                    .collect()
            }
        })
        .collect::<Vec<_>>()
        .join("/");
    if path.is_empty() {
        return "/".into();
    }
    if path.chars().count() > MAX_PATH_CHARS {
        let mut cut: String = path.chars().take(MAX_PATH_CHARS - 3).collect();
        cut.push_str("...");
        return cut;
    }
    path
}

/// A long run of token characters, such as a JWT or an API key, rather than a word.
fn looks_opaque(segment: &str) -> bool {
    segment.len() >= OPAQUE_SEGMENT_CHARS
        && segment.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'%' | b'=' | b'+')
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn sends_failing_in_a_row_or_a_dropped_link_turn_the_report_not_ok() {
        let health = A2AHealth::new();
        health.set_registered_peers(3);
        let fresh = health.report(true);
        assert!(fresh.ok);
        assert_eq!(fresh.registered_peers, 3);
        assert_eq!(fresh.last_success_ms, None);
        assert!(!health.report(false).ok, "no link to the daemon is not ok");

        health.record_send_failure(10);
        assert!(health.report(true).ok, "one failure is a blip");
        health.record_send_failure(20);
        let failing = health.report(true);
        assert!(!failing.ok);
        assert_eq!(failing.consecutive_send_failures, 2);
        assert_eq!(failing.last_failure_ms, Some(20));

        health.record_send_ok(30);
        let recovered = health.report(true);
        assert!(recovered.ok);
        assert_eq!(recovered.consecutive_send_failures, 0);
        assert_eq!(recovered.last_success_ms, Some(30));
        assert_eq!(recovered.last_failure_ms, Some(20));

        health.record_inbound(40, "bob", "direct");
        assert_eq!(health.report(true).last_inbound_ms, Some(40));
    }

    #[test]
    fn busy_is_not_a_latched_peer_failure_and_cannot_hide_one() {
        let health = A2AHealth::new();
        health.record_rejection(1, 429, "/a2a", "host_backpressure");
        assert_eq!(health.report(true).rejected_requests, 1);
        assert_eq!(
            health.report(true).protocol_health(),
            (HealthStatus::Running, None)
        );
        for reason in [
            "host_unavailable",
            crate::server::HOST_UNCONFIRMED,
            "binding_or_freshness_rejected",
            crate::server::FROM_THE_FUTURE,
        ] {
            health.record_rejection(2, 503, "/a2a", reason);
            health.record_rejection(3, 429, "/a2a", "host_backpressure");
            let (status, detail) = health.report(true).protocol_health();
            assert_eq!(status, HealthStatus::Error);
            assert!(detail.unwrap().contains(reason));
        }
    }

    #[test]
    fn protocol_health_is_an_error_while_sends_fail_or_the_latest_delivery_was_refused() {
        // With no client to publish to, recording still works.
        let health = A2AHealth::new();
        assert_eq!(
            health.report(true).protocol_health(),
            (HealthStatus::Running, None)
        );
        // Anyone can send junk or a bad signature: counted, but not an error.
        health.record_rejection(9, 401, "/a2a", "invalid_signature");
        assert_eq!(
            health.report(true).protocol_health(),
            (HealthStatus::Running, None)
        );
        health.record_rejection(10, 503, "/a2a", "host_unavailable");
        health.record_rejection(10, 400, "/a2a", "invalid_json");
        let (status, detail) = health.report(true).protocol_health();
        assert_eq!(status, HealthStatus::Error);
        assert!(
            detail.unwrap().contains("(503 host_unavailable)"),
            "a stranger's later junk doesn't hide a peer's failure"
        );
        // A message taken in the same millisecond counts as getting through.
        health.record_inbound(10, "bob", "direct");
        assert_eq!(
            health.report(true).protocol_health(),
            (HealthStatus::Running, None)
        );
        health.record_send_failure(12);
        health.record_send_failure(13);
        let (status, detail) = health.report(true).protocol_health();
        assert_eq!(status, HealthStatus::Error);
        assert!(
            detail
                .unwrap()
                .starts_with("2 sends to other agents failed")
        );
    }

    #[test]
    fn a_relay_that_stops_answering_is_an_error_and_a_blip_is_not() {
        let health = A2AHealth::new();
        let lost = || {
            Some(RelayError {
                status: None,
                why: "timed out".into(),
                arrival: crate::sense::Arrival::Possible,
            })
        };
        let status = || health.report(true).protocol_health();
        health.record_relay("https://r.example", 1, None);
        for at in [2, 3] {
            health.record_relay("https://r.example", at, lost());
        }
        assert_eq!(status().0, HealthStatus::Running);
        health.record_relay("https://r.example", 4, lost());
        let (said, detail) = status();
        assert_eq!(said, HealthStatus::Error);
        assert!(detail.unwrap().contains("isn't answering (timed out)"));
        assert_eq!(health.report(true).relay.unwrap().last_ok_ms, Some(1));
        health.record_relay("https://r.example", 5, None);
        assert_eq!(status().0, HealthStatus::Running);
    }

    #[test]
    fn a_rejection_keeps_a_scrubbed_path_and_the_senses_own_reason() {
        let health = A2AHealth::new();
        health.register_secret("  sense-token-0451  ");
        health.register_secret("sense-token-0451");
        health.register_secret("   ");
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJwZWVyIn0.c2lnbmF0dXJlLXNpZ25hdHVyZQ";
        let kept = health.record_rejection(
            7,
            401,
            &format!("/a2a/sense-token-0451/{jwt}/x\u{7}y?token=leak#frag"),
            "invalid_signature",
        );
        assert_eq!(kept.status, 401);
        assert_eq!(kept.reason, "invalid_signature");
        assert_eq!(kept.path, "/a2a/[REDACTED]/[REDACTED]/x?y");
        let report = health.report(true);
        assert_eq!(report.rejected_requests, 1);
        assert_eq!(report.last_rejection, Some(kept));
        let json = serde_json::to_string(&report).unwrap();
        for leaked in ["sense-token-0451", jwt, "leak", "frag"] {
            assert!(!json.contains(leaked), "{leaked} leaked: {json}");
        }
    }

    #[test]
    fn a_path_is_bounded_and_never_empty() {
        assert_eq!(scrub_path("", &[]), "/");
        assert_eq!(scrub_path("?only=query", &[]), "/");
        let long = format!("/{}", "a-b/".repeat(60));
        let cut = scrub_path(&long, &[]);
        assert_eq!(cut.chars().count(), MAX_PATH_CHARS);
        assert!(cut.ends_with("..."));
        assert_eq!(
            scrub_path("/.well-known/agent-card.json", &[]),
            "/.well-known/agent-card.json"
        );
        assert_eq!(
            scrub_path("/a2a/did:key:z6MkPeer", &[]),
            "/a2a/did:key:z6MkPeer"
        );
    }
}
