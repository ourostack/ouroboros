//! `ouro-v2 doctor` and `ouro-v2 status` through the real entry point: one line per enabled
//! sense (red, with its fix and who makes it, when nothing answers there), and the counts-only
//! runtime self-healing scorecard read from `state/ouro.db` (stuck sense turns, sends with no
//! receipt, habits failing repeatedly), with no private text in its JSON.

use ouro_arc::{
    ArcStore, HabitReceipt, InboundEvent, KIND_HABITS, SideEffectAttempt, bundle_db_path,
};
use ouro_cli::{EXIT_DONE, EXIT_FINDINGS, Output, run};
use ouro_core::{CancelToken, ModelError, ModelExecutor, ModelRequest, ModelStream};
use ouro_daemon::nerves::imessage_health::codes;
use ouro_daemon::{ControlConfig, ControlServer, Daemon, SyntheticModel};
use serde_json::{Value, json};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const PLANTED: &str = "PLANTED-PRIVATE-TEXT";
const MIN: u64 = 60_000;

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn bundle(dir: &Path, name: &str, senses: Value) -> PathBuf {
    let root = dir.join(format!("{name}.ouro"));
    write(
        &root,
        "agent.json",
        &json!({
            "name": name,
            "outward": {"provider": "synthetic", "model": "m1"},
            "inner": {"provider": "synthetic", "model": "m1"},
            "senses": senses,
        })
        .to_string(),
    );
    write(&root, "psyche/SOUL.md", "I keep promises.");
    root
}

fn call(args: &[&str]) -> Output {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    run(&args, &mut Cursor::new(Vec::new()))
}

fn json_of(out: &Output) -> Value {
    let text = if out.stdout.is_empty() {
        &out.stderr
    } else {
        &out.stdout
    };
    serde_json::from_str(text.trim()).unwrap()
}

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

fn diagnostic<'a>(doctor: &'a Value, code: &str) -> &'a Value {
    doctor["data"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == code)
        .unwrap_or_else(|| panic!("no `{code}` diagnostic in {doctor}"))
}

fn check(doctor: &Value, name: &str) -> Option<bool> {
    doctor["data"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == name)
        .map(|c| c["ok"] == true)
}

fn codes_of(doctor: &Value) -> Vec<String> {
    doctor["data"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn doctor_prints_one_line_per_sense_and_says_who_fixes_a_red_one() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(
        dir.path(),
        "teamsy",
        json!({"cli": {"enabled": true}, "teams": {"enabled": true}}),
    );
    let b = root.to_str().unwrap();

    let text = call(&["doctor", "--bundle", b]);
    assert_eq!(text.exit, EXIT_FINDINGS, "{}", text.stdout);
    let lines: Vec<&str> = text.stdout.lines().collect();
    assert_eq!(lines[0], "teamsy: 2 red", "{}", text.stdout);
    assert_eq!(
        lines[1],
        "  teams    red    the daemon isn't running, so nothing is answering here. Fix (agent-runnable): run `ouro-v2 restart --agent teamsy`, which also starts it, then check again",
        "{}",
        text.stdout
    );
    assert_eq!(
        lines[2],
        "  lanes    green  outward synthetic/m1, inner synthetic/m1"
    );
    let macos = if cfg!(target_os = "macos") {
        ", macOS access"
    } else {
        ""
    };
    assert_eq!(
        lines[3],
        format!(
            "  daemon  unproven  couldn't check messages waiting for an answer, running turns{macos}, installed senses: the daemon isn't running, or didn't give its full status"
        )
    );
    // On one machine, the copies line is the other red one.
    assert!(
        lines[4].starts_with("  copies   red    `sync` is off in agent.json"),
        "{}",
        text.stdout
    );
    assert_eq!(lines[5], "  work     green  nothing stuck");
    assert!(lines[6].starts_with("  bundle   green"), "{}", text.stdout);
    for area in ["mcp", "waiting", "turns"] {
        assert!(
            lines.iter().any(|line| {
                line.split_whitespace()
                    .take(3)
                    .eq([area, "unproven", "not"])
            }),
            "{}",
            text.stdout
        );
    }

    let v = json_of(&call(&["doctor", "--bundle", b, "--json"]));
    assert_eq!(v["data"]["ok"], false);
    assert_eq!(check(&v, "senses_answering"), Some(false));
    let teams = &v["data"]["senses"][0];
    assert_eq!(teams["sense"], "teams");
    assert_eq!(teams["code"], "daemon_not_running");
    assert_eq!(teams["actor"], "agent-runnable");
    assert_eq!(v["data"]["lines"][0]["area"], "teams");
    assert_eq!(v["data"]["self_healing"]["senses"]["teams"]["ok"], false);
}

/// A store holding one stuck sense turn, one fresh one, one send with no receipt, a habit whose
/// last two runs failed (one short of the streak that warns), and private text in every
/// payload, digest and summary.
fn seed_stuck_work(root: &Path) {
    let now = now_ms();
    let db = bundle_db_path(root);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let arc = ArcStore::open(&db).unwrap();
    for (key, age) in [
        ("imessage:chat:stuck", 60 * MIN),
        ("imessage:chat:fresh", MIN),
    ] {
        let payload = json!({"sense_id": "imessage", "key": key, "params": {"text": PLANTED}});
        arc.record_inbound(
            &InboundEvent {
                transport: "imessage",
                idempotency_key: key,
                payload: &payload,
            },
            now - age,
        )
        .unwrap();
    }
    arc.begin_side_effect(
        &SideEffectAttempt {
            idempotency_key: "out:stuck",
            action: "sense.outbound",
            digest: PLANTED,
            supports_idempotency: true,
            can_reconcile: false,
        },
        now - 30 * MIN,
    )
    .unwrap();
    arc.put_record(KIND_HABITS, "standup-notes", &json!({"status": "active"}))
        .unwrap();
    for (i, outcome) in ["failed", "completed", "failed", "timed_out"]
        .iter()
        .enumerate()
    {
        let ran_at = now - (5 - i as u64) * 60 * MIN;
        arc.record_habit_receipt(&HabitReceipt::new(
            format!("rcpt-{i}"),
            "standup-notes",
            "habit",
            ran_at,
            *outcome,
            1,
            format!("{PLANTED} summary"),
            false,
        ))
        .unwrap();
    }
}

/// A bundle's path as a suggested command shows it: Windows paths need quotes.
fn shown(bundle: &Path) -> String {
    ouro_core::ouro_cli::path_word(bundle)
}

#[test]
fn doctor_and_status_count_stuck_runtime_work_without_private_text() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "stuck", json!({"cli": {"enabled": true}}));
    let b = root.to_str().unwrap();
    seed_stuck_work(&root);

    let doctor = call(&["doctor", "--bundle", b, "--json"]);
    assert_eq!(doctor.exit, EXIT_FINDINGS, "{}", doctor.stdout);
    let v = json_of(&doctor);
    assert_eq!(v["data"]["ok"], false);
    assert_eq!(check(&v, "runtime_self_healing"), Some(false));
    for code in [codes::TURN_STUCK, codes::OUTBOUND_SEND_UNRESOLVED] {
        let d = diagnostic(&v, code);
        assert_eq!(d["severity"], "warning", "{d}");
        assert_eq!(d["actor"], "agent-runnable", "{d}");
        assert!(!d["repair"].as_str().unwrap().is_empty(), "{d}");
    }
    assert!(
        diagnostic(&v, codes::TURN_STUCK)["repair"]
            .as_str()
            .unwrap()
            .contains("ouro-v2 restart --agent "),
    );
    assert!(
        !codes_of(&v).contains(&codes::HABIT_FAILING_REPEATEDLY.to_string()),
        "the success before the last two failures ends the streak short of three"
    );

    let healing = &v["data"]["self_healing"];
    assert_eq!(healing["healthy"], false);
    assert_eq!(healing["state_db"], "present");
    assert_eq!(healing["incomplete_turns"]["count"], 2);
    assert_eq!(healing["incomplete_turns"]["stuck"], 1);
    let oldest = healing["incomplete_turns"]["oldest_age_ms"]
        .as_u64()
        .unwrap();
    assert!((60 * MIN..61 * MIN).contains(&oldest), "{oldest}");
    assert_eq!(healing["unresolved_outbound_sends"]["count"], 1);
    assert_eq!(healing["unresolved_outbound_sends"]["stuck"], 1);
    assert_eq!(healing["repeated_habit_failures"]["count"], 0);
    assert_eq!(
        healing["breaches"],
        json!([codes::TURN_STUCK, codes::OUTBOUND_SEND_UNRESOLVED])
    );
    assert!(
        !doctor.stdout.contains(PLANTED),
        "doctor leaked private text: {}",
        doctor.stdout
    );

    let status = call(&["status", "--bundle", b, "--json"]);
    assert_eq!(status.exit, EXIT_DONE, "{}", status.stdout);
    let s = json_of(&status);
    assert_eq!(s["data"]["self_healing"]["breaches"], healing["breaches"]);
    assert_eq!(
        s["data"]["self_healing"]["incomplete_turns"]["stuck"],
        healing["incomplete_turns"]["stuck"]
    );
    assert_eq!(
        s["next"][0]["command"],
        format!("ouro-v2 doctor --bundle {} --json", shown(Path::new(b))),
        "{}",
        s["next"]
    );
    assert!(!status.stdout.contains(PLANTED), "{}", status.stdout);

    let text = call(&["status", "--bundle", b]);
    assert!(
        text.stdout.lines().any(|line| line
            == format!("  self-healing: 1 stuck sense turn(s), 1 send(s) without a receipt; `ouro-v2 doctor --bundle {}` says how to repair it", shown(Path::new(b)))),
        "{}",
        text.stdout
    );
}

#[test]
fn a_habit_failing_three_runs_in_a_row_is_named_with_its_streak() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "habits", json!({"cli": {"enabled": true}}));
    let now = now_ms();
    let db = bundle_db_path(&root);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let arc = ArcStore::open(&db).unwrap();
    arc.put_record(
        KIND_HABITS,
        "inbox-sweep",
        &json!({"frontmatter": {"status": "active"}}),
    )
    .unwrap();
    for (i, outcome) in ["failed", "budget_exceeded", "loop_broken"]
        .iter()
        .enumerate()
    {
        arc.record_habit_receipt(&HabitReceipt::new(
            format!("rcpt-{i}"),
            "inbox-sweep",
            "habit",
            now - (3 - i as u64) * 60 * MIN,
            *outcome,
            1,
            format!("{PLANTED} summary"),
            false,
        ))
        .unwrap();
    }
    drop(arc);

    let doctor = call(&["doctor", "--bundle", root.to_str().unwrap(), "--json"]);
    assert_eq!(doctor.exit, EXIT_FINDINGS, "{}", doctor.stdout);
    let v = json_of(&doctor);
    let message = diagnostic(&v, codes::HABIT_FAILING_REPEATEDLY)["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        message.contains("1 active habit(s) failed their last 3 or more runs: `inbox-sweep` (3 in a row, latest loop_broken"),
        "{message}"
    );
    let healing = &v["data"]["self_healing"];
    assert_eq!(healing["repeated_habit_failures"]["count"], 1);
    assert_eq!(healing["repeated_habit_failures"]["longest_streak"], 3);
    assert_eq!(
        healing["breaches"],
        json!([codes::HABIT_FAILING_REPEATEDLY])
    );
    let scorecard = healing.to_string();
    assert!(
        !scorecard.contains("inbox-sweep") && !scorecard.contains(PLANTED),
        "the scorecard holds numbers only: {scorecard}"
    );
}

#[test]
fn a_fresh_bundle_reads_as_healthy_with_every_counter_at_zero() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "fresh", json!({"cli": {"enabled": true}}));
    let b = root.to_str().unwrap();

    let doctor = call(&["doctor", "--bundle", b, "--json"]);
    assert_eq!(doctor.exit, EXIT_FINDINGS, "{}", doctor.stdout);
    let v = json_of(&doctor);
    // Healthy, and on one machine alone: its copies line is its one red line.
    let red: Vec<&Value> = v["data"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["ok"] == false)
        .map(|l| &l["area"])
        .collect();
    assert_eq!(red, [&json!("copies")], "{}", doctor.stdout);
    let healing = &v["data"]["self_healing"];
    assert_eq!(healing["healthy"], true);
    assert_eq!(healing["incomplete_turns"]["count"], 0);
    assert_eq!(healing["incomplete_turns"]["oldest_age_ms"], Value::Null);
    assert_eq!(healing["unresolved_outbound_sends"]["count"], 0);
    assert_eq!(healing["repeated_habit_failures"]["count"], 0);
    assert_eq!(healing["rejected_webhooks"], Value::Null);
    assert_eq!(healing["senses"], json!({}));
    assert_eq!(healing["imessage_probe"], Value::Null);

    let s = json_of(&call(&["status", "--bundle", b, "--json"]));
    assert_eq!(s["data"]["self_healing"]["healthy"], true);
    assert_eq!(s["data"]["status"], "stopped");
    let bundle = shown(Path::new(b));
    let next: Vec<&Value> = s["next"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| &step["command"])
        .collect();
    assert_eq!(
        next[..2],
        [
            &json!(format!("ouro-v2 up --bundle {bundle} --json")),
            &json!(format!(
                "ouro-v2 run-turn --bundle {bundle} --message <text> --json"
            )),
        ],
        "a healthy, stopped agent is started, or given its work: {}",
        s["next"]
    );
}

/// Says when it is asked, then answers once the test lets it.
struct Held(Mutex<(Sender<()>, Receiver<()>)>);

impl ModelExecutor for Held {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        let held = self.0.lock().unwrap();
        let _ = held.0.send(());
        let _ = held.1.recv_timeout(std::time::Duration::from_secs(60));
        SyntheticModel.complete(r, c)
    }
}

#[test]
fn doctor_asks_the_running_daemon_whether_an_old_turn_is_still_moving() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "longturn", json!({"cli": {"enabled": true}}));
    let ((asked_tx, asked), (release, held)) = (channel(), channel());
    let server = ControlServer::start(
        Arc::new(Daemon::open(&root).unwrap()),
        Arc::new(Held(Mutex::new((asked_tx, held)))),
        None,
        ControlConfig::default(),
    )
    .unwrap();
    let client = server.client();
    let turn = std::thread::spawn(move || {
        client.post_message("planning", &json!({"message": "hi", "trust": "family"}))
    });
    asked
        .recv_timeout(std::time::Duration::from_secs(60))
        .unwrap();
    // Its message came in from a sense 40 minutes ago.
    let arc = ArcStore::open(&bundle_db_path(&root)).unwrap();
    let payload = json!({"sense_id": "cli",
        "params": {"transport": "cli", "conversation_id": "planning"}});
    let since = now_ms() - 40 * MIN;
    arc.record_inbound(
        &InboundEvent {
            transport: "cli",
            idempotency_key: "cli:planning:1",
            payload: &payload,
        },
        since,
    )
    .unwrap();
    arc.begin_turn("cli:planning:1", 3, since).unwrap();

    let doctor = || {
        json_of(&call(&[
            "doctor",
            "--bundle",
            root.to_str().unwrap(),
            "--json",
        ]))
    };
    let stuck = |report: &Value| codes_of(report).contains(&codes::TURN_STUCK.to_string());
    let moving = doctor();
    assert!(!stuck(&moving), "{moving}");

    // The same record with no turn running it is stuck.
    release.send(()).unwrap();
    turn.join().unwrap().unwrap();
    let left = doctor();
    assert!(stuck(&left), "{left}");
}

/// The program itself, on a real Mac without Housesitter's job, as GitHub's are.
#[cfg(target_os = "macos")]
#[test]
fn doctor_says_a_mac_that_gets_texts_lacks_the_job_that_finds_a_dead_line_to_apple() {
    use std::io::{Read, Write};
    if Path::new("/Library/LaunchDaemons/bot.ouro.housesitter.push-line.plist").exists() {
        eprintln!("skipped: this Mac has the job");
        return;
    }
    let health = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/health", health.local_addr().unwrap());
    std::thread::spawn(move || {
        for asked in health.incoming() {
            let mut asked = asked.unwrap();
            let _ = asked.read(&mut [0; 4096]);
            let body = json!({"ok": true, "consecutive_send_failures": 0, "rejected_webhooks": 0, "apple_push": "receiving"}).to_string();
            let _ = write!(
                asked,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(
        dir.path(),
        "texted",
        json!({"imessage": {"enabled": true, "health_url": url}}),
    );
    let config = dir.path().join("housesitter.json");
    for (kind, said) in [("personal", 1), ("work", 0)] {
        std::fs::write(&config, json!({"fleet": {"kind": kind}}).to_string()).unwrap();
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["doctor", "--json", "--bundle"])
            .arg(&root)
            .env("HOUSESITTER_CONFIG", &config)
            .output()
            .unwrap();
        let doctor: Value = serde_json::from_slice(&out.stdout).unwrap();
        let lines = doctor["data"]["lines"].as_array().unwrap();
        let found: Vec<_> = lines.iter().filter(|l| l["area"] == "apple line").collect();
        assert_eq!(found.len(), said, "{kind}: {doctor}");
        for line in found {
            assert_eq!(line["ok"], false);
            assert!(
                line["fix"]
                    .as_str()
                    .unwrap()
                    .contains("push-line --install")
            );
        }
    }
}
