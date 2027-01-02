//! A daemon started while its credential store can't be read, as after a restart before the vault
//! opens: its turns wait, status says what for, and each is answered once the store opens. A turn
//! whose provider refuses the credential waits the same way, for one that works.

use crate::patience::{PATIENCE, until_some as until};
use ouro_arc::{ArcStore, InboundEvent, ScheduledTask, TurnStatus};
use ouro_core::policy::ApprovalAnswer;
use ouro_core::redact::SecretRedactor;
use ouro_core::{CancelToken, Clock, ManualClock, ModelExecutor, SystemClock, Trust};
use ouro_daemon::credentials::{CredentialLookup, CredentialManager, SECOND_COPILOT};
use ouro_daemon::{
    ControlClient, ControlConfig, ControlServer, Daemon, DaemonError, DaemonTurnRunner,
    KeychainBackend, MemoryKeychain, TurnRequest, VaultSecretBackend,
};
use ouro_mind::LaneName;
use ouro_sense_host::runner::TurnRunner;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MESSAGE: &str = "mcp-v1:desk:1";
const REMINDER: &str = "scheduled:rem-1:1000";

/// A vault that refuses every read until it is opened.
struct Vault {
    open: AtomicBool,
    credential: String,
}

impl VaultSecretBackend for Vault {
    fn get_secret(&self, item: &str, field: &str) -> Result<Option<String>, String> {
        if !self.open.load(Ordering::SeqCst) {
            return Err("the vault is locked".into());
        }
        let ours = item == "providers/github-copilot" && field == "apiKey";
        Ok(ours.then(|| self.credential.clone()))
    }
    fn set_secret(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        Err("read only".into())
    }
    fn delete_secret(&self, _: &str, _: &str) -> Result<(), String> {
        Err("read only".into())
    }
    fn backend_name(&self) -> &'static str {
        "vaultwarden"
    }
}

/// A provider on this machine that answers every request, and notes the credential and body of each.
/// It refuses a revoked credential.
fn provider() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let notes = Arc::clone(&asked);
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = BufReader::new(client.unwrap());
            let (mut line, mut length) = (String::new(), 0);
            let mut credential = String::new();
            client.read_line(&mut line).unwrap();
            while line.trim() != "" {
                line.clear();
                client.read_line(&mut line).unwrap();
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("authorization")
                {
                    credential = value.trim().to_string();
                }
            }
            let mut request = vec![0; length];
            client.read_exact(&mut request).unwrap();
            let chunk = json!({"choices": [{"index": 0, "delta": {"content": "Here now."},
                "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 12_000, "completion_tokens": 3}});
            let (status, body) = if credential.contains("revoked") {
                ("401 Unauthorized", "the token is revoked".to_string())
            } else if credential.contains("out-of-quota") {
                ("402 Payment Required", "no quota left".to_string())
            } else {
                ("200 OK", format!("data: {chunk}\n\ndata: [DONE]\n\n"))
            };
            let request = String::from_utf8_lossy(&request);
            notes
                .lock()
                .unwrap()
                .push(format!("{credential} {request}"));
            let _ = write!(
                client.get_mut(),
                "HTTP/1.1 {status}\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (url, asked)
}

struct World {
    _dir: tempfile::TempDir,
    store: ArcStore,
    vault: Arc<Vault>,
    asked: Arc<Mutex<Vec<String>>>,
    daemon: Arc<Daemon>,
    model: Arc<dyn ModelExecutor>,
}

/// A throwaway agent with a reminder and a habit due, whose vault is shut.
fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("throwaway.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    let lane = json!({"provider": "github-copilot", "model": "gemini-4-neon"});
    let agent = json!({"name": "throwaway", "outward": lane, "inner": lane});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::create_dir_all(root.join("habits")).unwrap();
    std::fs::write(
        root.join("habits/pulse.md"),
        "---\ntitle: Pulse\ncadence: 30m\nstatus: active\nlastRun: 2026-12-10T08:00:00Z\n---\nLook around.\n",
    )
    .unwrap();
    let store = ArcStore::open_bundle(&root).unwrap();
    let reminder: ScheduledTask = serde_json::from_value(json!({
        "id": "rem-1", "title": "Note it", "prompt": "note it",
        "schedule": "1970-01-01T00:00:01Z", "next_run_ms": 1000, "last_run_ms": null,
        "enabled": true, "one_shot": true, "status": "active",
    }))
    .unwrap();
    store.create_scheduled_task(&reminder).unwrap();

    let (url, asked) = provider();
    let vault = Arc::new(Vault {
        open: AtomicBool::new(false),
        credential: json!({"token": "gho_throwaway_0123456789", "base_url": url}).to_string(),
    });
    let creds = CredentialManager::new("throwaway", Arc::new(SecretRedactor::new()))
        .with_keychain(Arc::new(MemoryKeychain::new()))
        .with_vault(Arc::clone(&vault) as Arc<dyn VaultSecretBackend>);
    let daemon = Arc::new(
        Daemon::open(&root)
            .unwrap()
            .with_credentials(Arc::new(creds)),
    );
    let model = daemon.deferred_lane_executor(LaneName::Outward, &CredentialLookup::default());
    World {
        _dir: dir,
        store,
        vault,
        asked,
        daemon,
        model,
    }
}

fn serve(w: &World) -> ControlServer {
    let (daemon, model) = (Arc::clone(&w.daemon), Arc::clone(&w.model));
    ControlServer::start(daemon, model, None, ControlConfig::default()).unwrap()
}

/// What `n` waiting turns wait for.
fn waiting(daemon: &Daemon, n: u64) -> Value {
    until("the turns wait", || {
        let wait = daemon.status().unwrap()["credential_waits"].get(0)?.clone();
        (wait["turns"] == n).then_some(wait)
    })
}

/// The message used no attempt, and nothing claimed the reminder: another copy of the agent may
/// run it, and it can still be paused or cancelled.
fn unstarted(store: &ArcStore) {
    let turn = store.turn_attempt(MESSAGE).unwrap().unwrap();
    assert_eq!((turn.status, turn.attempts), (TurnStatus::Pending, 0));
    assert_eq!(turn.last_error, None);
    assert!(store.turn_attempt(REMINDER).unwrap().is_none());
    let task = store.get_scheduled_task("rem-1").unwrap().unwrap();
    assert_eq!(task.body.status, "active");
}

#[test]
fn turns_wait_for_an_unreadable_credential_and_run_once_it_opens() {
    let w = world();
    let server = serve(&w);
    let (store, asked, daemon) = (&w.store, &w.asked, &w.daemon);
    let client = server.client();

    std::thread::scope(|s| {
        let reply = s.spawn(|| {
            client.post_message(
                "desk",
                &json!({"message": "are you there?", "inbound_key": MESSAGE, "transport": "mcp"}),
            )
        });
        let wait = waiting(daemon, 3);
        assert_eq!(wait["provider"], "github-copilot");
        assert_eq!(wait["why"], "the vault is locked");
        let status = daemon.status().unwrap();
        assert_eq!(status["can_answer"], false, "{status}");
        assert_eq!(status["cannot_answer"]["reason"], "credential_store");
        unstarted(store);
        assert!(asked.lock().unwrap().is_empty());

        w.vault.open.store(true, Ordering::SeqCst);
        let reply: Value = reply.join().unwrap().unwrap();
        assert_eq!(reply["text"], "Here now.", "{reply}");
        until("the reminder's turn ends", || {
            let (status, attempts, _) = committed_turn(store, REMINDER)?;
            (status == TurnStatus::Completed && attempts == 1).then_some(())
        });
    });
    until("the habit's turn ends", || {
        let receipt = store.latest_habit_receipt("pulse").unwrap()?;
        (receipt.outcome == "completed").then_some(())
    });
    let status = daemon.status().unwrap();
    assert_eq!(status["credential_waits"], json!([]), "nothing waits now");
}

/// `ouro-v2 auth` runs in another process, so it stores the credential and then tells the daemon.
#[test]
fn a_running_daemon_uses_a_replaced_credential_from_its_next_turn_once_told() {
    let w = world();
    let (url, asked) = provider();
    let keychain = Arc::new(MemoryKeychain::new());
    let store = |token: &str| {
        let secret = json!({"token": token, "base_url": url}).to_string();
        let (service, item) = ("ouroboros-v2.throwaway", "providers/github-copilot");
        keychain.set(service, item, &secret).unwrap();
    };
    store("gho_before_0123456789");
    let creds = CredentialManager::new("throwaway", Arc::new(SecretRedactor::new()))
        .with_keychain(Arc::clone(&keychain) as Arc<dyn KeychainBackend>);
    let root = w.daemon.bundle().root().to_path_buf();
    let daemon = Arc::new(
        Daemon::open(root)
            .unwrap()
            .with_credentials(Arc::new(creds)),
    );
    let model = daemon.deferred_lane_executor(LaneName::Outward, &CredentialLookup::default());
    let server = ControlServer::start(daemon, model, None, ControlConfig::default()).unwrap();
    let client = server.client();
    // The habit and the reminder run beside these turns, and one that began before the change quotes
    // the messages so far, so each message has its own words.
    let sent = std::cell::Cell::new(0);
    let used = |lane: &str| {
        sent.set(sent.get() + 1);
        let message = format!("Is it raining in town {}?", sent.get());
        asked.lock().unwrap().clear();
        let turn = json!({"message": message, "lane": lane});
        let reply: Value = client.post_message("desk", &turn).unwrap();
        assert_eq!(reply["text"], "Here now.", "{reply}");
        let asked = asked.lock().unwrap();
        let request = asked.iter().find(|r| r.contains(&message)).unwrap();
        request.split(" {").next().unwrap().to_string()
    };
    assert_eq!(used("outward"), "Bearer gho_before_0123456789");

    store("gho_after_0123456789");
    assert_eq!(
        client.reload_credential("anthropic").unwrap()["lanes"],
        json!([])
    );
    assert_eq!(used("outward"), "Bearer gho_before_0123456789");

    let told = client.reload_credential("github-copilot").unwrap();
    assert_eq!(told["lanes"], json!(["outward", "inner"]));
    assert_eq!(used("outward"), "Bearer gho_after_0123456789");
    assert_eq!(used("inner"), "Bearer gho_after_0123456789");

    // The daemon asks with the second though the first works, and remembers how it went.
    let test = || client.action("test_second_sign_in", &json!({})).unwrap()["tested"].clone();
    assert_eq!(test()["stored"], false);
    let second = json!({"token": "gho_spare_0123456789", "base_url": url}).to_string();
    let (service, item) = ("ouroboros-v2.throwaway", "providers/github-copilot-second");
    keychain.set(service, item, &second).unwrap();
    client.reload_credential("github-copilot-second").unwrap();
    asked.lock().unwrap().clear();
    let tested = test();
    assert!(tested["asked"][0]["answered_ms"].is_number(), "{tested}");
    assert!(
        asked
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.contains("gho_spare_"))
    );
    let status = client.status().unwrap();
    let spare = status["sign_ins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["credential"] == "github-copilot-second");
    assert!(spare.unwrap()["answered_ms_ago"].is_number(), "{status}");
    assert_eq!(
        client
            .post("/v1/actions/reload_credential", &json!({}))
            .unwrap()
            .0,
        400
    );
}

/// Before turns waited for the vault, a message that found it shut failed and was left pending.
#[test]
fn a_message_an_older_daemon_failed_never_runs_late_and_the_agent_is_told() {
    let w = world();
    let mut left = serde_json::to_value(TurnRequest::new("desk", "are you there?")).unwrap();
    left["owner"] = json!({"boot": "gone", "owner_pid": 999_999_999, "owner_start": 0});
    let event = InboundEvent {
        transport: "mcp",
        idempotency_key: MESSAGE,
        payload: &left,
    };
    let why = "provider `github-copilot` cannot read its credential from `vaultwarden`";
    w.store.record_inbound(&event, 1000).unwrap();
    w.store.begin_turn(MESSAGE, 3, 1000).unwrap();
    w.store.fail_turn(MESSAGE, why, 3).unwrap();

    let _server = serve(&w);
    let turn = || w.store.turn_attempt(MESSAGE).unwrap().unwrap();
    assert_eq!(turn().status, TurnStatus::Abandoned);
    assert_eq!(turn().last_error.as_deref(), Some(why));
    let wakes: Vec<_> = w.store.list_scheduled_tasks().unwrap();
    let wakes: Vec<_> = wakes.iter().filter(|t| t.id != "rem-1").collect();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert!(wakes[0].prompt.contains(&format!("- `{MESSAGE}`: {why}")));

    // The wake itself waits for the vault, and runs once it opens.
    waiting(&w.daemon, 3);
    w.vault.open.store(true, Ordering::SeqCst);
    until("the agent is told", || {
        let task = w.store.get_scheduled_task(&wakes[0].id).unwrap()?;
        (task.body.status == "completed").then_some(())
    });
    assert_eq!(turn().attempts, 1, "the message itself never ran late");
}

#[test]
fn a_daemon_that_stops_while_turns_wait_leaves_them_unstarted_for_the_next() {
    let w = world();
    let mut server = serve(&w);
    let client = server.client();
    std::thread::scope(|s| {
        s.spawn(|| {
            let _ = client.post_message(
                "desk",
                &json!({"message": "are you there?", "inbound_key": MESSAGE, "transport": "mcp"}),
            );
        });
        waiting(&w.daemon, 3);
        let asked_to_stop = Instant::now();
        server.shutdown();
        assert!(asked_to_stop.elapsed() < Duration::from_secs(3));
    });
    unstarted(&w.store);
}

#[test]
fn a_chat_turn_waits_too() {
    let w = world();
    let runner = DaemonTurnRunner::new(
        Arc::clone(&w.daemon),
        Arc::clone(&w.model),
        LaneName::Outward,
    );
    // Reading a credential can take long, so `is_ready` goes by the last look, and none was taken.
    assert!(runner.is_ready());
    std::thread::scope(|s| {
        let ready = s.spawn(|| runner.wait_ready());
        waiting(&w.daemon, 1);
        assert!(!ready.is_finished() && !runner.is_ready());
        w.vault.open.store(true, Ordering::SeqCst);
        assert!(ready.join().unwrap() && runner.is_ready());
    });
}

#[test]
fn a_ready_chat_defers_new_work_after_shutdown_instead_of_asking_the_model() {
    let w = world();
    let runner = DaemonTurnRunner::new(
        Arc::clone(&w.daemon),
        Arc::clone(&w.model),
        LaneName::Outward,
    );
    std::thread::scope(|s| {
        let ready = s.spawn(|| runner.wait_ready());
        waiting(&w.daemon, 1);
        w.vault.open.store(true, Ordering::SeqCst);
        assert!(ready.join().unwrap());
    });
    let mut server = serve(&w);
    server.shutdown();
    let before = w.asked.lock().unwrap().len();
    assert!(!runner.wait_ready());
    let request = TurnRequest::new("new-chat-during-shutdown", "Are you there?");
    let reply = w.daemon.run_turn(&request, w.model.as_ref()).unwrap();
    assert_eq!(reply.status, "in_progress", "{reply:?}");
    assert_eq!(w.asked.lock().unwrap().len(), before);
}

/// Answering it at once would run the tool and then fail, with the answer used up.
#[test]
fn an_answered_approval_waits_before_its_tool_runs() {
    let w = world();
    let answer = ApprovalAnswer {
        checkpoint_id: "cp-1".into(),
        digest: "d".into(),
        approved: true,
        actor_trust: Trust::Family,
    };
    let req = TurnRequest::new("desk", "");
    std::thread::scope(|s| {
        let model = Arc::clone(&w.model);
        let resumed = s.spawn(|| {
            w.daemon
                .resume_with_cancel_arc(&req, &answer, model, CancelToken::new())
        });
        waiting(&w.daemon, 1);
        assert!(!resumed.is_finished());
        w.vault.open.store(true, Ordering::SeqCst);
        let ended = resumed.join().unwrap().unwrap_err();
        assert!(
            matches!(ended, DaemonError::NoPendingApproval(_)),
            "{ended}"
        );
    });
}

#[test]
fn a_waiting_message_can_be_cancelled() {
    let w = world();
    let server = serve(&w);
    let client = server.client();
    std::thread::scope(|s| {
        let reply = s.spawn(|| {
            client.post_message(
                "desk",
                &json!({"message": "are you there?", "inbound_key": MESSAGE, "transport": "mcp"}),
            )
        });
        waiting(&w.daemon, 3);
        client.cancel_turn("desk").unwrap();
        let _ = reply.join().unwrap();
    });
    assert!(!w.vault.open.load(Ordering::SeqCst));
    assert!(w.asked.lock().unwrap().is_empty(), "no model was asked");
    waiting(&w.daemon, 2);
}

/// How an editor closes an approval it cancelled: only the answer is recorded, so no model is
/// needed.
#[test]
fn a_cancelled_decline_does_not_wait() {
    let w = world();
    let declined = ApprovalAnswer {
        checkpoint_id: "cp-1".into(),
        digest: "d".into(),
        approved: false,
        actor_trust: Trust::Family,
    };
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let (done, ended) = std::sync::mpsc::channel();
    let (daemon, model) = (Arc::clone(&w.daemon), Arc::clone(&w.model));
    std::thread::spawn(move || {
        let req = TurnRequest::new("desk", "");
        let _ = done.send(daemon.resume_with_cancel_arc(&req, &declined, model, cancelled));
    });
    assert!(ended.recv_timeout(PATIENCE).is_ok(), "it waited");
}

const REVOKED: &str = "gho_revoked_0123456789";
const WORKS: &str = "gho_works_0123456789";

/// A throwaway agent whose stored credential its provider refuses.
struct Revoked {
    w: World,
    keychain: Arc<MemoryKeychain>,
    url: String,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Revoked {
    fn new() -> Self {
        Self::with_clock(Arc::new(SystemClock))
    }

    fn with_clock(clock: Arc<dyn Clock>) -> Self {
        let (url, asked) = provider();
        let mut it = Self {
            w: world(),
            keychain: Arc::new(MemoryKeychain::new()),
            url,
            asked,
        };
        it.store(REVOKED);
        it.start(clock);
        it
    }

    fn store(&self, token: &str) {
        self.store_as("github-copilot", token);
    }

    fn store_as(&self, name: &str, token: &str) {
        let secret = json!({"token": token, "base_url": self.url}).to_string();
        let item = format!("providers/{name}");
        self.keychain
            .set("ouroboros-v2.throwaway", &item, &secret)
            .unwrap();
    }

    fn keep_only_a_revoked_spare(&self) {
        let (service, item) = ("ouroboros-v2.throwaway", "providers/github-copilot");
        self.keychain.set(service, item, "").unwrap();
        self.store_as(SECOND_COPILOT, "revoked-spare");
    }

    /// The daemon of a new start on the same bundle.
    fn start(&mut self, clock: Arc<dyn Clock>) {
        let creds = CredentialManager::new("throwaway", Arc::new(SecretRedactor::new()))
            .with_keychain(Arc::clone(&self.keychain) as Arc<dyn KeychainBackend>);
        self.start_with(clock, creds);
    }

    fn start_with(&mut self, clock: Arc<dyn Clock>, creds: CredentialManager) {
        let daemon = Daemon::open(self.w.daemon.bundle().root()).unwrap();
        self.w.daemon = Arc::new(daemon.with_clock(clock).with_credentials(Arc::new(creds)));
        let lookup = CredentialLookup::default();
        self.w.model = self
            .w
            .daemon
            .deferred_lane_executor(LaneName::Outward, &lookup);
    }

    /// The next daemon, with the last one's process gone, which here it shares.
    fn next_start(&mut self) {
        let db = ouro_arc::bundle_db_path(self.w.daemon.bundle().root());
        let gone = "UPDATE inbound_journal SET payload = json_set(payload, '$.owner.boot', 'gone', '$.owner.owner_pid', 999999999)";
        rusqlite::Connection::open(db)
            .unwrap()
            .execute(gone, [])
            .unwrap();
        self.start(Arc::new(SystemClock));
    }

    /// How many requests with the credential that works asked `what`, and didn't just quote it.
    fn answered(&self, what: &str) -> usize {
        let what = format!("\\n{what}\"");
        let asked = self.asked.lock().unwrap();
        asked
            .iter()
            .filter(|r| r.contains(WORKS) && r.contains(&what))
            .count()
    }

    fn turn(&self, key: &str) -> Option<(TurnStatus, u32, Option<String>)> {
        committed_turn(&self.w.store, key)
    }
}

/// The turn as last saved. `turn_attempt` waits for the write lock, and repeating that while a
/// daemon is saving can fail with "database is locked".
fn committed_turn(store: &ArcStore, key: &str) -> Option<(TurnStatus, u32, Option<String>)> {
    let sql = "SELECT json_array(status, attempts, last_error) FROM turn_attempts \
               WHERE inbound_key = ?1";
    let turn = store.find_payload(sql, &[key]).unwrap()?;
    let (saved, attempts, error): (String, u32, _) = serde_json::from_value(turn).unwrap();
    use TurnStatus::{Abandoned, Completed, Pending, Running};
    let status = [Pending, Running, Completed, Abandoned]
        .into_iter()
        .find(|status| status.as_str() == saved);
    Some((status.unwrap(), attempts, error))
}

fn message(key: &str) -> Value {
    json!({"message": "are you there?", "inbound_key": key, "transport": "mcp"})
}

fn repaired_while_waiting(name: &str, missing: Option<&str>) {
    repaired_beside("revoked-spare", name, missing);
}

fn repaired_beside(spare: &str, name: &str, missing: Option<&str>) {
    let clock = Arc::new(ManualClock::new(SystemClock.now_ms()));
    let r = Revoked::with_clock(clock.clone());
    if missing == Some("github-copilot") {
        r.keychain
            .set("ouroboros-v2.throwaway", "providers/github-copilot", "")
            .unwrap();
    }
    if missing != Some(SECOND_COPILOT) {
        r.store_as(SECOND_COPILOT, spare);
    }
    let server = serve(&r.w);
    let client = server.client();
    std::thread::scope(|s| {
        let reply = s.spawn(|| client.post_message("desk", &message(MESSAGE)));
        assert_eq!(waiting(&r.w.daemon, 3)["refused"], true);
        assert_eq!(r.turn(MESSAGE), Some((TurnStatus::Running, 1, None)));
        if missing != Some(SECOND_COPILOT) {
            assert!(r.asked.lock().unwrap().iter().any(|q| q.contains(spare)));
        }
        if missing == Some("github-copilot") {
            let replacement = json!({"token": WORKS, "base_url": r.url}).to_string();
            r.w.daemon.credentials().store(name, &replacement).unwrap();
        } else {
            r.store_as(name, WORKS);
        }
        if missing == Some(name) {
            // Another reader may see a newly added sign-in before the waiting model does.
            assert!(r.w.daemon.credentials().status(name, false).configured);
        }
        clock.advance(60_000);
        let deadline = Instant::now() + PATIENCE;
        while !reply.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if !reply.is_finished() {
            client.cancel_turn("desk").unwrap();
            panic!("the same turn never took the repaired {name}");
        }
        assert_eq!(reply.join().unwrap().unwrap()["text"], "Here now.");
    });
    assert_eq!(r.turn(MESSAGE), Some((TurnStatus::Completed, 1, None)));
    assert_eq!(r.answered("are you there?"), 1);
    until("all turns use the repair", || {
        (r.w.daemon.status().unwrap()["credential_waits"] == json!([])).then_some(())
    });
    let reloaded =
        r.w.daemon
            .telemetry()
            .into_iter()
            .filter(|event| event.name == "credential_reloaded")
            .count();
    assert_eq!(reloaded, 1, "the three turns share one replacement");
}

#[test]
fn a_waiting_turn_notices_a_replaced_sign_in_without_being_told() {
    repaired_while_waiting("github-copilot", Some(SECOND_COPILOT));
}

#[test]
fn a_waiting_turn_notices_a_replaced_second_sign_in_without_being_told() {
    repaired_while_waiting(SECOND_COPILOT, None);
}

#[test]
fn a_waiting_turn_notices_a_replaced_second_sign_in_that_was_only_out_of_quota() {
    repaired_beside("out-of-quota-spare", SECOND_COPILOT, None);
}

#[test]
fn a_waiting_turn_notices_a_new_second_sign_in_even_if_already_cached() {
    repaired_while_waiting(SECOND_COPILOT, Some(SECOND_COPILOT));
}

#[test]
fn a_turn_with_only_the_spare_notices_a_new_primary_even_if_already_cached() {
    repaired_while_waiting("github-copilot", Some("github-copilot"));
}

#[test]
fn an_unchanged_sign_in_keeps_its_refusal_and_the_wait_can_still_be_cancelled() {
    let clock = Arc::new(ManualClock::new(SystemClock.now_ms()));
    let r = Revoked::with_clock(clock.clone());
    let server = serve(&r.w);
    let client = server.client();
    std::thread::scope(|s| {
        let reply = s.spawn(|| client.post_message("desk", &message(MESSAGE)));
        waiting(&r.w.daemon, 3);
        clock.advance(60_000);
        until("another refusal of the same credential", || {
            let status = r.w.daemon.status().unwrap();
            let refusal = &status["sign_ins"][0]["refused"];
            (refusal["last_ms_ago"] == 0 && refusal["for_ms"] == 60_000).then_some(())
        });
        assert_eq!(waiting(&r.w.daemon, 3)["waiting_ms"], 60_000);
        assert_eq!(r.turn(MESSAGE), Some((TurnStatus::Running, 1, None)));
        assert!(
            !r.w.daemon
                .telemetry()
                .iter()
                .any(|event| event.name == "credential_reloaded")
        );
        client.cancel_turn("desk").unwrap();
        assert!(reply.join().unwrap().is_err());
    });
    waiting(&r.w.daemon, 2);
}

#[test]
fn cancellation_does_not_wait_for_a_slow_retry_read() {
    let clock = Arc::new(ManualClock::new(SystemClock.now_ms()));
    let mut r = Revoked::new();
    let (started, reading) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let resume = Mutex::new(resume);
    let first = AtomicBool::new(true);
    let creds = CredentialManager::new("throwaway", Arc::new(SecretRedactor::new()))
        .with_keychain(r.keychain.clone())
        .with_provider_vault(Arc::new(move |name| {
            assert_eq!(name, SECOND_COPILOT);
            if !first.swap(false, Ordering::SeqCst) {
                started.send(()).unwrap();
                resume.lock().unwrap().recv_timeout(PATIENCE).unwrap();
            }
            Ok(None)
        }));
    r.start_with(clock.clone(), creds);
    let daemon = &r.w.daemon;
    daemon.interrupted_turns().unwrap();
    let cancel = CancelToken::new();
    let turn = TurnRequest::new("desk", "are you there?");
    let (sent, reply) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        s.spawn(|| {
            sent.send(daemon.run_turn_unjournaled(&turn, r.w.model.as_ref(), cancel.clone()))
                .unwrap();
        });
        waiting(daemon, 1);
        clock.advance(60_000);
        reading.recv_timeout(PATIENCE).unwrap();
        cancel.cancel();
        let result = reply.recv_timeout(Duration::from_secs(3));
        release.send(()).unwrap();
        assert!(
            result
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("cancelled")
        );
    });
    assert_eq!(daemon.status().unwrap()["credential_waits"], json!([]));
}

#[test]
fn quota_alone_does_not_start_a_sign_in_wait_or_try_the_spare() {
    let r = Revoked::new();
    r.store("out-of-quota");
    r.store_as(SECOND_COPILOT, WORKS);
    let server = serve(&r.w);
    let error = server
        .client()
        .post_message("desk", &message(MESSAGE))
        .unwrap_err();
    assert!(error.contains("402"), "{error}");
    assert_eq!(r.w.daemon.status().unwrap()["credential_waits"], json!([]));
    assert!(
        r.asked
            .lock()
            .unwrap()
            .iter()
            .all(|q| q.contains("out-of-quota"))
    );
}

/// The message is sent again meanwhile, as on 2026-12-25: both calls get the one answer.
#[test]
fn turns_wait_out_a_refused_sign_in_and_a_message_sent_twice_is_answered_once() {
    let r = Revoked::new();
    let status = r.w.daemon.status().unwrap();
    assert_eq!(status["can_answer"], Value::Null, "nothing was asked yet");
    assert_eq!(status["cannot_answer"], Value::Null);
    let server = serve(&r.w);
    let client = server.client();
    let again = "mcp-v1:desk:2";
    std::thread::scope(|s| {
        let first = s.spawn(|| client.post_message("desk", &message(MESSAGE)));
        // The habit, the reminder and the message.
        let wait = waiting(&r.w.daemon, 3);
        assert_eq!(wait["refused"], true);
        let status = r.w.daemon.status().unwrap();
        assert_eq!(status["ready"], true);
        assert_eq!(status["can_answer"], false, "{status}");
        let cannot = &status["cannot_answer"];
        assert_eq!(cannot["reason"], "sign_in");
        assert_eq!(cannot["provider"], "github-copilot");
        assert!(
            cannot["why"].as_str().unwrap().contains("HTTP 401"),
            "{cannot}"
        );
        assert!(wait["why"].as_str().unwrap().contains("HTTP 401"), "{wait}");
        let second = s.spawn(|| client.post_message("desk", &message(again)));
        until("the second is there", || r.turn(again));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(r.turn(MESSAGE), Some((TurnStatus::Running, 1, None)));

        r.store(WORKS);
        client.reload_credential("github-copilot").unwrap();
        for reply in [first, second] {
            let reply: Value = reply.join().unwrap().unwrap();
            assert_eq!(reply["text"], "Here now.", "{reply}");
        }
    });
    assert_eq!(r.answered("are you there?"), 1);
    let done = Some((TurnStatus::Completed, 1, None));
    assert_eq!(r.turn(MESSAGE), done);
    until("the reminder's turn ends", || {
        (r.turn(REMINDER) == done).then_some(())
    });
    until("the habit's turn ends", || {
        let receipt = r.w.store.latest_habit_receipt("pulse").unwrap()?;
        (receipt.outcome == "completed").then_some(())
    });
    let status = r.w.daemon.status().unwrap();
    assert_eq!(status["credential_waits"], json!([]), "nothing waits now");
    assert_eq!(status["can_answer"], true, "{status}");
    assert_eq!(status["cannot_answer"], Value::Null);
}

/// A chat's request can be asked a second time, and its refusal still has to reach the wait.
#[test]
fn a_chats_turn_waits_out_a_refused_sign_in_too() {
    let r = Revoked::new();
    let server = serve(&r.w);
    let client = server.client();
    let mut sent = message(MESSAGE);
    sent["transport"] = json!("teams");
    std::thread::scope(|s| {
        let reply = s.spawn(|| client.post_message("desk", &sent));
        // The habit, the reminder and the message.
        assert_eq!(waiting(&r.w.daemon, 3)["refused"], true);
        r.store(WORKS);
        client.reload_credential("github-copilot").unwrap();
        let reply: Value = reply.join().unwrap().unwrap();
        assert_eq!(reply["text"], "Here now.", "{reply}");
    });
}

/// The turn was made for the model that was refused, and the one that answers counts differently.
#[test]
fn a_model_changed_during_the_wait_leaves_no_count_as_the_old_ones() {
    let r = Revoked::new();
    let root = r.w.daemon.bundle().root().to_path_buf();
    let server = serve(&r.w);
    let client = server.client();
    let evening = json!({"message": "Good evening.", "transport": "mcp"});
    std::thread::scope(|s| {
        let reply = s.spawn(|| client.post_message("desk", &message(MESSAGE)));
        waiting(&r.w.daemon, 3);
        let lane = json!({"provider": "github-copilot", "model": "gemini-4-argon"});
        let agent = json!({"name": "throwaway", "outward": lane, "inner": lane});
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        // Another turn's start is what reads the new `agent.json`.
        let other = s.spawn(|| client.post_message("other", &evening));
        until("the new model is asked", || {
            let asked = r.asked.lock().unwrap();
            let new = |q: &String| q.contains("gemini-4-argon");
            asked.iter().any(new).then_some(())
        });
        r.store(WORKS);
        client.reload_credential("github-copilot").unwrap();
        let reply: Value = reply.join().unwrap().unwrap();
        assert_eq!(reply["text"], "Here now.", "{reply}");
        let _: Value = other.join().unwrap().unwrap();
    });
    let asked = r.asked.lock().unwrap().clone();
    let moved = |q: &String| {
        let new = q.contains(WORKS) && q.contains("gemini-4-argon");
        new && q.contains("\\nare you there?\"")
    };
    assert!(asked.iter().any(moved), "the waiting turn moved on");
    let counted = || {
        let kept = std::fs::read_dir(root.join("state/session-usage"));
        let names = kept.into_iter().flatten().map(|f| f.unwrap().file_name());
        names
            .filter(|n| n.to_string_lossy().contains("desk"))
            .count()
    };
    assert_eq!(counted(), 0, "the turn was made for the old model");

    let next = json!({"message": "And now?", "inbound_key": "mcp-v1:desk:9", "transport": "mcp"});
    let _: Value = client.post_message("desk", &next).unwrap();
    assert_eq!(counted(), 1, "the new model's own turn");
}

/// The agent of [`Revoked`] with this `agent.json`, after one message was answered or refused:
/// what status then says of the next. It also holds a `copilot` credential that works.
fn after_a_message(agent: &Value) -> Value {
    let mut r = Revoked::new();
    let root = r.w.daemon.bundle().root().to_path_buf();
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::remove_file(root.join("habits/pulse.md")).unwrap();
    let works = json!({"token": WORKS, "base_url": r.url}).to_string();
    let (service, item) = ("ouroboros-v2.throwaway", "providers/copilot");
    r.keychain.set(service, item, &works).unwrap();
    r.next_start();
    let server = serve(&r.w);
    let client = server.client();
    std::thread::scope(|s| {
        s.spawn(|| drop(client.post_message("desk", &message(MESSAGE))));
        let status = until("status knows", || {
            let status = r.w.daemon.status().unwrap();
            (!status["can_answer"].is_null()).then_some(status)
        });
        client.cancel_turn("desk").unwrap();
        status
    })
}

/// The inner lane has no fallback, and the refusal its reminder gets says nothing about a reply.
#[test]
fn a_refused_sign_in_with_a_working_fallback_can_still_answer() {
    let lane = json!({"provider": "github-copilot", "model": "gemini-4-neon"});
    let mut agent = json!({"name": "throwaway", "outward": lane, "inner": lane});
    assert_eq!(after_a_message(&agent)["can_answer"], false);

    let fallback = json!([{"provider": "copilot", "model": "gemini-4-neon"}]);
    agent["providerFallback"] = json!({"enabled": true, "outward": fallback});
    let status = after_a_message(&agent);
    assert_eq!(status["can_answer"], true, "{status}");
    assert_eq!(status["cannot_answer"], Value::Null);
}

#[test]
fn a_lane_with_no_stored_sign_in_cannot_answer() {
    let lane = json!({"provider": "minimax", "model": "MiniMax-M2"});
    let agent = json!({"name": "throwaway", "outward": lane, "inner": lane});
    let status = after_a_message(&agent);
    assert_eq!(status["can_answer"], false, "{status}");
    assert_eq!(status["cannot_answer"]["reason"], "sign_in");
    assert_eq!(status["cannot_answer"]["provider"], "minimax");
}

#[test]
fn a_restart_while_turns_wait_for_a_sign_in_costs_them_nothing() {
    let mut r = Revoked::new();
    // More starts than a turn has attempts that fail.
    for start in 1..=4 {
        let mut server = serve(&r.w);
        let client = server.client();
        std::thread::scope(|s| {
            s.spawn(|| drop(client.post_message("desk", &message(MESSAGE))));
            waiting(&r.w.daemon, 3);
            let asked_to_stop = Instant::now();
            server.shutdown();
            assert!(asked_to_stop.elapsed() < Duration::from_secs(3));
        });
        until("the turn is let go", || {
            (r.turn(MESSAGE)? == (TurnStatus::Pending, start, None)).then_some(())
        });
        drop(server);
        r.next_start();
    }
    r.store(WORKS);
    r.next_start();
    let _server = serve(&r.w);
    until("the message is answered", || {
        (r.turn(MESSAGE)? == (TurnStatus::Completed, 5, None)).then_some(())
    });
    assert_eq!(r.answered("are you there?"), 1);
    until("the reminder's turn ends", || {
        (r.turn(REMINDER)?.0 == TurnStatus::Completed).then_some(())
    });
}

#[test]
fn a_turn_waiting_for_a_sign_in_can_be_cancelled() {
    let r = Revoked::new();
    let server = serve(&r.w);
    let client = server.client();
    std::thread::scope(|s| {
        let reply = s.spawn(|| client.post_message("desk", &message(MESSAGE)));
        waiting(&r.w.daemon, 3);
        client.cancel_turn("desk").unwrap();
        let _ = reply.join().unwrap();
    });
    waiting(&r.w.daemon, 2);
}

/// A one-off command has a person in front of it, who can sign in.
#[test]
fn a_command_hears_of_a_refused_sign_in_at_once() {
    let r = Revoked::new();
    let turn = TurnRequest::new("desk", "are you there?");
    let error = r.w.daemon.run_turn(&turn, r.w.model.as_ref()).unwrap_err();
    assert!(error.to_string().contains("HTTP 401"), "{error}");
}

/// A throwaway agent whose vault, once `stalls` is set, answers `slow` with nothing until it is
/// cleared, and otherwise fails. Counts the reads since.
fn with_a_bad_vault(
    clock: Arc<ManualClock>,
    slow: bool,
) -> (Revoked, Arc<AtomicBool>, Arc<AtomicUsize>) {
    let mut r = Revoked::new();
    let (bad, reads) = (Arc::new(AtomicBool::new(false)), Arc::default());
    let (stalls, count): (_, Arc<AtomicUsize>) = (Arc::clone(&bad), Arc::clone(&reads));
    let creds = CredentialManager::new("throwaway", Arc::new(SecretRedactor::new()))
        .with_keychain(r.keychain.clone())
        .with_provider_vault(Arc::new(move |_| {
            if !stalls.load(Ordering::SeqCst) {
                return Ok(None);
            }
            count.fetch_add(1, Ordering::SeqCst);
            if !slow {
                return Err("the vault is away".into());
            }
            until("the vault answers", || {
                (!stalls.load(Ordering::SeqCst)).then_some(())
            });
            Ok(None)
        }));
    r.start_with(clock, creds);
    (r, bad, reads)
}

/// Ends the turn that a failed check leaves waiting, so the test fails instead of hanging.
struct Cancels<'a>(&'a ControlClient);

impl Drop for Cancels<'_> {
    fn drop(&mut self) {
        let _ = self.0.cancel_turn("desk");
    }
}

/// `name` is repaired in the keychain while the vault is asked for a sign-in the machine doesn't
/// keep, and the vault answers, with nothing, only after the turn or as soon as it is repaired.
fn repaired_while_the_vault_stalls(name: &str, answers_first: bool) {
    let clock = Arc::new(ManualClock::new(SystemClock.now_ms()));
    let (r, stalls, reads) = with_a_bad_vault(clock.clone(), true);
    if name == SECOND_COPILOT {
        r.keep_only_a_revoked_spare();
    }
    let server = serve(&r.w);
    let client = server.client();
    let (sent, reply) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        s.spawn(|| {
            let _ = sent.send(client.post_message("desk", &message(MESSAGE)));
        });
        let _cancels = Cancels(&client);
        waiting(&r.w.daemon, 3);
        stalls.store(true, Ordering::SeqCst);
        clock.advance(60_000);
        until("the vault is read", || {
            (reads.load(Ordering::SeqCst) > 0).then_some(())
        });
        r.store_as(name, WORKS);
        if answers_first {
            stalls.store(false, Ordering::SeqCst);
        }
        // Less than the vault takes, and than a turn waits before it looks again.
        let answer = reply.recv_timeout(PATIENCE / 2);
        let stalled = stalls.swap(false, Ordering::SeqCst);
        assert_eq!(answer.unwrap().unwrap()["text"], "Here now.");
        assert_eq!(stalled, !answers_first);
        let reads = reads.load(Ordering::SeqCst);
        assert_eq!(reads, 1, "the three turns share one read");
    });
}

#[test]
fn a_sign_in_repaired_in_the_keychain_is_used_while_the_vault_stalls() {
    repaired_while_the_vault_stalls("github-copilot", false);
}

#[test]
fn a_repaired_spare_is_used_while_the_vault_stalls_over_the_missing_primary() {
    repaired_while_the_vault_stalls(SECOND_COPILOT, false);
}

#[test]
fn a_repaired_spare_is_used_after_the_vault_failed_over_the_missing_primary() {
    let clock = Arc::new(ManualClock::new(SystemClock.now_ms()));
    let (r, fails, reads) = with_a_bad_vault(clock.clone(), false);
    r.keep_only_a_revoked_spare();
    let server = serve(&r.w);
    let client = server.client();
    let (sent, reply) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        s.spawn(|| {
            let _ = sent.send(client.post_message("desk", &message(MESSAGE)));
        });
        let _cancels = Cancels(&client);
        waiting(&r.w.daemon, 3);
        fails.store(true, Ordering::SeqCst);
        clock.advance(60_000);
        until("the vault is read", || {
            (reads.load(Ordering::SeqCst) > 0).then_some(())
        });
        r.store_as(SECOND_COPILOT, WORKS);
        let answer = until("the repaired spare is used", || {
            clock.advance(60_000);
            reply.recv_timeout(Duration::from_secs(1)).ok()
        });
        assert_eq!(answer.unwrap()["text"], "Here now.");
    });
}

#[test]
fn a_sign_in_repaired_just_before_the_vault_answers_nothing_is_used_at_once() {
    repaired_while_the_vault_stalls("github-copilot", true);
}

#[test]
fn turns_waiting_for_one_sign_in_read_a_failing_vault_and_say_so_once() {
    let clock = Arc::new(ManualClock::new(SystemClock.now_ms()));
    let (r, fails, reads) = with_a_bad_vault(clock.clone(), false);
    let server = serve(&r.w);
    let client = server.client();
    std::thread::scope(|s| {
        s.spawn(|| {
            let _ = client.post_message("desk", &message(MESSAGE));
        });
        let _cancels = Cancels(&client);
        waiting(&r.w.daemon, 3);
        fails.store(true, Ordering::SeqCst);
        let asked = r.asked.lock().unwrap().len();
        clock.advance(60_000);
        until("every turn asks again", || {
            (r.asked.lock().unwrap().len() >= asked + 3).then_some(())
        });
        let telemetry = r.w.daemon.telemetry();
        let unread = telemetry
            .iter()
            .filter(|e| e.name.ends_with("sign_in_unread"));
        assert_eq!(unread.count(), 1);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    });
}
