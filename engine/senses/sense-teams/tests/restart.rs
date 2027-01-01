//! A message Teams got a 200 for reaches the agent once, whatever the sense or the host does.

use crate::common::*;
use crate::patience::until;
use ouro_sense_sdk::telemetry::NullSink;
use ouro_sense_sdk::testing::{MockHost, PATIENCE};
use ouro_sense_sdk::{ClientError, InboundAck, InboundParams, Limits, RpcError, code};
use sense_teams::jwt::{JwtValidator, StaticKeySet};
use sense_teams::{
    Hub, InboundSink, Stager, StagerConfig, StaticToken, TeamsConfig, TeamsSense, Webhook,
    WebhookConfig,
};
use serde_json::{Value, json};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const T: Duration = Duration::from_secs(20);
/// Long enough for a second copy of a message to show itself.
const QUIET: Duration = Duration::from_millis(1500);

fn with_file(fake: &Fake, id: &str, text: &str) -> Value {
    let mut act = message(&fake.url, id, text);
    act["attachments"] = json!([{
        "contentType": "application/vnd.microsoft.teams.file.download.info",
        "name": "plan.txt",
        "content": {"downloadUrl": format!("{}/plan.txt", fake.url), "fileType": "txt"},
    }]);
    act
}

/// A host that takes messages, or answers each with `refusal`.
#[derive(Default)]
struct Sink {
    taken: Mutex<Vec<InboundParams>>,
    tries: Mutex<usize>,
    refusal: Mutex<Option<i64>>,
    down: Mutex<bool>,
}

impl InboundSink for Sink {
    fn send_inbound(&self, params: &InboundParams) -> Result<InboundAck, ClientError> {
        *self.tries.lock().unwrap() += 1;
        if *self.down.lock().unwrap() {
            return Err(ClientError::NotConnected);
        }
        if let Some(code) = *self.refusal.lock().unwrap() {
            return Err(ClientError::Rejected(RpcError::new(code, "refused")));
        }
        self.taken.lock().unwrap().push(params.clone());
        Ok(InboundAck {
            accepted: true,
            duplicate: false,
            seq: Some(1),
        })
    }
}

impl Sink {
    fn is_down() -> Arc<Self> {
        let sink = Self::default();
        *sink.down.lock().unwrap() = true;
        Arc::new(sink)
    }

    fn set_down(&self, down: bool) {
        *self.down.lock().unwrap() = down;
    }

    fn texts(&self) -> Vec<String> {
        let taken = self.taken.lock().unwrap();
        taken.iter().map(said).collect()
    }

    /// What it took, once it has `n` and no more follow.
    fn exactly(&self, n: usize) -> Vec<InboundParams> {
        until("enough messages arrive", || {
            self.taken.lock().unwrap().len() >= n
        });
        std::thread::sleep(QUIET);
        let taken = self.taken.lock().unwrap().clone();
        assert_eq!(taken.len(), n, "{taken:?}");
        taken
    }
}

fn said(p: &InboundParams) -> String {
    match &p.content_blocks[..] {
        [ouro_sense_sdk::ContentBlock::Text { text }] => text.clone(),
        other => format!("{other:?}"),
    }
}

fn webhook<S: InboundSink>(staging: &Path, sink: &Arc<S>) -> Webhook {
    let mut stager = StagerConfig::new(staging.to_path_buf());
    stager.allow_loopback_http = true;
    Webhook::new(
        JwtValidator::new(Arc::new(StaticKeySet::new(vec![key().jwk.clone()])), APP_ID),
        WebhookConfig {
            allowed_tenants: vec![],
            allow_loopback_http: true,
        },
        Arc::new(Hub::new()),
        Arc::new(Stager::new(
            stager,
            Arc::new(StaticToken("bot-token".into())),
        )),
        Arc::<S>::clone(sink),
        Arc::new(NullSink),
    )
}

fn post(webhook: &Webhook, act: &Value) -> u16 {
    let auth = bearer(act["serviceUrl"].as_str().unwrap());
    let reply = webhook.handle(Some(&auth), act.to_string().as_bytes());
    reply.status
}

/// The files that hold what still waits for the host.
fn kept(staging: &Path) -> Vec<std::path::PathBuf> {
    let Ok(files) = std::fs::read_dir(staging.join(".waiting")) else {
        return vec![];
    };
    let files = files.map(|f| f.unwrap().path());
    files
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect()
}

/// `sense-teams` itself, with no host behind its socket.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_without_a_host(dir: &Path, fake: &Fake) -> (Process, String) {
    let keys = json!({"keys": [key().jwk_json()]});
    let openid = json!({"jwks_uri": format!("{}/keys", fake.url)});
    fake.serve_file("/keys", keys.to_string().as_bytes());
    fake.serve_file("/openid", openid.to_string().as_bytes());
    for name in ["token", "app-secret"] {
        std::fs::write(dir.join(name), "synthetic").unwrap();
    }
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = free.local_addr().unwrap();
    drop(free);
    let sense = Command::new(env!("CARGO_BIN_EXE_sense-teams"))
        .arg("--sense-socket")
        .arg(dir.join("nobody.sock"))
        .arg("--token-file")
        .arg(dir.join("token"))
        .args(["--listen", &listen.to_string(), "--app-id", APP_ID])
        .arg("--app-secret-file")
        .arg(dir.join("app-secret"))
        .arg("--staging-dir")
        .arg(dir.join("staging"))
        .arg("--state-dir")
        .arg(dir.join("state"))
        .args(["--openid-url", &format!("{}/openid", fake.url)])
        .arg("--allow-loopback-http")
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    until("the sense listens", || {
        std::net::TcpStream::connect(listen).is_ok()
    });
    (Process(sense), format!("http://{listen}/api/messages"))
}

fn post_to(url: &str, act: &Value) -> u16 {
    let auth = bearer(act["serviceUrl"].as_str().unwrap());
    let sent = ureq::post(url)
        .timeout(T)
        .set("Content-Type", "application/json")
        .set("Authorization", &auth)
        .send_string(&act.to_string());
    match sent {
        Ok(r) => r.status(),
        Err(ureq::Error::Status(status, _)) => status,
        Err(e) => panic!("transport error: {e}"),
    }
}

fn inbound_within(host: &MockHost, timeout: Duration) -> Option<InboundParams> {
    match host.recv_method("sense.inbound", timeout)? {
        ouro_sense_sdk::Frame::Request { params, .. } => {
            Some(serde_json::from_value(params).unwrap())
        }
        _ => panic!("inbound is a request"),
    }
}

/// The real process: it answers 200 with the host away, is killed, and the next one, with a
/// host, hands the message over. The one after that has nothing left to hand over.
#[test]
fn a_killed_sense_loses_no_file_it_answered_200() {
    survives_a_kill(|fake| with_file(fake, "f1", "read this"), "read this");
}

#[test]
fn a_killed_sense_loses_no_words_sent_while_the_host_was_away() {
    survives_a_kill(|fake| message(&fake.url, "t1", "and this"), "and this");
}

fn survives_a_kill(act: impl Fn(&Fake) -> Value, text: &str) {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::start();
    fake.serve_file("/plan.txt", b"synthetic plan");
    let (mut process, url) = start_without_a_host(dir.path(), &fake);
    let act = act(&fake);
    assert_eq!(post_to(&url, &act), 200);
    process.0.kill().unwrap();
    process.0.wait().unwrap();

    for expected in [Some(text), None] {
        let (host, connector) = MockHost::new("secret", Limits::default(), true);
        let mut cfg = TeamsConfig::new(APP_ID, "127.0.0.1:0", dir.path().join("staging"));
        cfg.allow_loopback_http = true;
        let sense = TeamsSense::start(
            cfg,
            "secret",
            Arc::new(connector),
            Arc::new(StaticKeySet::new(vec![key().jwk.clone()])),
            Arc::new(StaticToken("bot-token".into())),
            Arc::new(NullSink),
        )
        .unwrap();
        assert!(sense.client().wait_connected(PATIENCE));
        if let Some(text) = expected {
            let inbound =
                inbound_within(&host, PATIENCE).expect("a message Teams got a 200 for is gone");
            assert_eq!(said(&inbound), text);
            assert_eq!(inbound.attachments.is_empty(), act["attachments"].is_null());
            for file in &inbound.attachments {
                let read = std::fs::read(file.path.as_deref().unwrap());
                assert_eq!(read.unwrap(), b"synthetic plan");
            }
        }
        assert_eq!(inbound_within(&host, QUIET), None, "handed over twice");
        assert!(kept(&dir.path().join("staging")).is_empty());
        sense.stop();
    }
}

/// Stopped after the host took the message and before the sense forgot it, the sense hands it
/// over again under the same key, which the host knows (`InboundOutcome::Duplicate`).
#[test]
fn a_message_handed_over_twice_keeps_its_key() {
    let staging = tempfile::tempdir().unwrap();
    let fake = Fake::start();
    fake.serve_file("/plan.txt", b"synthetic plan");
    let sink = Sink::is_down();
    let first = webhook(staging.path(), &sink);
    assert_eq!(post(&first, &with_file(&fake, "f1", "read this")), 200);
    let file = kept(staging.path()).pop().expect("saved before the 200");
    let before = std::fs::read(&file).unwrap();
    sink.set_down(false);
    until("nothing is kept any more", || {
        kept(staging.path()).is_empty()
    });
    drop(first);

    std::fs::write(&file, before).unwrap();
    let again = Arc::new(Sink::default());
    let _second = webhook(staging.path(), &again);
    let (once, twice) = (sink.exactly(1), again.exactly(1));
    assert_eq!(once[0].idempotency_key, twice[0].idempotency_key);
    assert_eq!(once[0].attachments, twice[0].attachments);
    until("nothing is kept any more", || {
        kept(staging.path()).is_empty()
    });
}

/// Teams' link to a file works for a while only, so a file that is here isn't fetched again.
#[test]
fn a_file_already_fetched_outlives_its_link() {
    let staging = tempfile::tempdir().unwrap();
    let fake = Fake::start();
    fake.serve_file("/plan.txt", b"synthetic plan");
    let sink = Sink::is_down();
    let first = webhook(staging.path(), &sink);
    assert_eq!(post(&first, &with_file(&fake, "f1", "read this")), 200);
    until("the message is tried", || *sink.tries.lock().unwrap() > 0);
    drop(first);

    fake.fail_next_get(404);
    let up = Arc::new(Sink::default());
    let _second = webhook(staging.path(), &up);
    let taken = up.exactly(1);
    assert_eq!(taken[0].transport_meta.get("attachment_errors"), None);
    let path = taken[0].attachments[0].path.as_deref().unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"synthetic plan");
}

/// With the host away, words are kept too, since Teams doesn't promise to send again what got a
/// 503. They arrive once and in order, also when Teams does send one again.
#[test]
fn words_sent_while_the_host_is_away_arrive_once_and_in_order() {
    let staging = tempfile::tempdir().unwrap();
    let sink = Sink::is_down();
    let hook = webhook(staging.path(), &sink);
    let svc = "http://127.0.0.1:9";
    let words = ["send it", "wait", "don't"];
    for (i, text) in words.iter().enumerate() {
        assert_eq!(post(&hook, &message(svc, &format!("t{i}"), text)), 200);
    }
    assert_eq!(kept(staging.path()).len(), 3);
    assert_eq!(post(&hook, &message(svc, "t0", "send it")), 200);
    sink.set_down(false);
    // Sent once the host is back, it still goes behind those that wait.
    assert_eq!(post(&hook, &message(svc, "t3", "I mean it")), 200);
    sink.exactly(4);
    assert_eq!(sink.texts(), ["send it", "wait", "don't", "I mean it"]);
    until("nothing is kept any more", || {
        kept(staging.path()).is_empty()
    });
}

#[test]
fn a_message_that_cannot_be_kept_is_not_answered_200() {
    let dir = tempfile::tempdir().unwrap();
    // A file where the folder should be.
    let staging = dir.path().join("staging");
    std::fs::write(&staging, "").unwrap();
    let fake = Fake::start();
    let sink = Sink::is_down();
    let hook = webhook(&staging, &sink);
    assert_eq!(post(&hook, &with_file(&fake, "f1", "read this")), 503);
    assert_eq!(post(&hook, &message(&fake.url, "t1", "and this")), 503);
    // Not remembered as had, so Teams' next try gets through.
    std::fs::remove_file(&staging).unwrap();
    sink.set_down(false);
    assert_eq!(post(&hook, &with_file(&fake, "f1", "read this")), 200);
    assert_eq!(post(&hook, &message(&fake.url, "t1", "and this")), 200);
    sink.exactly(2);
}

/// A host that will never take a message ends the wait; one with a fault of its own doesn't.
#[test]
fn only_a_final_refusal_ends_the_wait() {
    let staging = tempfile::tempdir().unwrap();
    let fake = Fake::start();
    fake.serve_file("/plan.txt", b"synthetic plan");
    let sink = Arc::new(Sink::default());
    *sink.refusal.lock().unwrap() = Some(code::INTERNAL_ERROR);
    let hook = webhook(staging.path(), &sink);
    assert_eq!(post(&hook, &with_file(&fake, "f1", "read this")), 200);
    until("the message is tried", || *sink.tries.lock().unwrap() > 2);
    assert_eq!(kept(staging.path()).len(), 1);
    *sink.refusal.lock().unwrap() = Some(code::FORBIDDEN);
    until("nothing is kept any more", || {
        kept(staging.path()).is_empty()
    });
    let tries = *sink.tries.lock().unwrap();
    std::thread::sleep(QUIET);
    assert_eq!(*sink.tries.lock().unwrap(), tries);
    assert!(sink.taken.lock().unwrap().is_empty());
}

/// No network for a moment, as just after a machine starts, costs nobody their file.
#[test]
fn a_file_that_cannot_be_fetched_for_now_is_asked_for_again() {
    let staging = tempfile::tempdir().unwrap();
    let fake = Fake::start();
    fake.serve_file("/plan.txt", b"synthetic plan");
    fake.fail_next_get(503);
    fake.fail_next_get(503);
    let sink = Arc::new(Sink::default());
    let hook = webhook(staging.path(), &sink);
    assert_eq!(post(&hook, &with_file(&fake, "f1", "read this")), 200);
    let taken = sink.exactly(1);
    assert_eq!(taken[0].attachments.len(), 1);
    assert_eq!(taken[0].transport_meta.get("attachment_errors"), None);
}

#[test]
fn a_file_fetched_once_is_not_fetched_again_for_the_sake_of_another() {
    let staging = tempfile::tempdir().unwrap();
    let fake = Fake::start();
    fake.serve_file("/plan.txt", b"synthetic plan");
    fake.serve_file("/other.txt", b"another");
    fake.fail_next_get(200);
    fake.fail_next_get(503);
    let sink = Arc::new(Sink::default());
    let hook = webhook(staging.path(), &sink);
    let mut act = with_file(&fake, "f1", "read these");
    let mut other = act["attachments"][0].clone();
    other["name"] = json!("other.txt");
    other["content"]["downloadUrl"] = json!(format!("{}/other.txt", fake.url));
    act["attachments"].as_array_mut().unwrap().push(other);
    assert_eq!(post(&hook, &act), 200);
    let taken = sink.exactly(1);
    let names: Vec<_> = taken[0]
        .attachments
        .iter()
        .map(|a| a.name.as_deref())
        .collect();
    assert_eq!(names, [Some("plan.txt"), Some("other.txt")]);
    let asked = fake.requests.lock().unwrap();
    let paths: Vec<_> = asked.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, ["/plan.txt", "/other.txt", "/other.txt"]);
}

/// Half an emoji in a field nobody reads is no reason to lose the message.
#[test]
fn a_message_with_odd_json_still_arrives() {
    let staging = tempfile::tempdir().unwrap();
    let fake = Fake::start();
    fake.serve_file("/plan.txt", b"synthetic plan");
    let sink = Arc::new(Sink::default());
    let hook = webhook(staging.path(), &sink);
    let mut act = with_file(&fake, "f1", "read this");
    act["unread"] = json!("HALF");
    let body = act.to_string().replace("HALF", "\\ud83d");
    let reply = hook.handle(Some(&bearer(&fake.url)), body.as_bytes());
    assert_eq!(reply.status, 200);
    assert_eq!(sink.exactly(1)[0].attachments.len(), 1);
}

/// The host would drop the link of every chat each time one came that is too big for it.
#[test]
fn a_message_too_big_for_the_link_never_reaches_it() {
    let staging = tempfile::tempdir().unwrap();
    let sink = Arc::new(Sink::default());
    let hook = webhook(staging.path(), &sink);
    // Within what a POST may hold, but not once the host's own fields are around it.
    let text = "x".repeat(1024 * 1024 - 1000);
    let act = message("http://127.0.0.1:9", "t1", &text);
    assert_eq!(post(&hook, &act), 500);
    assert_eq!(*sink.tries.lock().unwrap(), 0);
    assert!(kept(staging.path()).is_empty());
}

/// A host link that hits a bug on one message.
#[derive(Default)]
struct Buggy {
    tries: Mutex<usize>,
    taken: Sink,
}

impl InboundSink for Buggy {
    fn send_inbound(&self, params: &InboundParams) -> Result<InboundAck, ClientError> {
        if said(params) == "bad" {
            *self.tries.lock().unwrap() += 1;
            panic!("synthetic bug");
        }
        self.taken.send_inbound(params)
    }
}

/// In a process of its own, because a sense's panic ends the process.
#[test]
fn a_bug_on_one_message_ends_neither_the_sense_nor_the_others() {
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "restart::one_bad_message"])
        .arg("--nocapture")
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&child.stdout);
    let err = String::from_utf8_lossy(&child.stderr);
    assert!(
        child.status.success() && out.contains("the rest arrived"),
        "{}: {out}\n{err}",
        child.status
    );
}

#[test]
#[ignore = "runs in its own process with the sense's fatal panic hook"]
fn one_bad_message() {
    ouro_sense_sdk::panics::end_process_on_panic();
    let staging = tempfile::tempdir().unwrap();
    let fake = Fake::start();
    fake.serve_file("/plan.txt", b"synthetic plan");
    let sink = Arc::new(Buggy::default());
    let hook = webhook(staging.path(), &sink);
    assert_eq!(post(&hook, &with_file(&fake, "f1", "bad")), 200);
    until("the message is tried", || *sink.tries.lock().unwrap() == 3);
    assert_eq!(post(&hook, &with_file(&fake, "f2", "good")), 200);
    until("the good message arrives", || {
        sink.taken.texts() == ["good"]
    });
    std::thread::sleep(QUIET);
    assert_eq!(*sink.tries.lock().unwrap(), 3, "left for the next start");
    assert_eq!(kept(staging.path()).len(), 1);
    println!("the rest arrived");
}
