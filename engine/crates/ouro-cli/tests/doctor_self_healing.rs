#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! `ouro-v2 doctor` and `ouro-v2 status` through the real entry point: sense-ahp's loopback
//! `/health` (healthy, refusing frames, cut off from the daemon, unreachable, no fixed address)
//! and the counts-only runtime self-healing scorecard read from `state/ouro.db` (stuck sense
//! turns, sends with no receipt, habits failing repeatedly), with no private text in its JSON.

use ouro_arc::{
    ArcStore, HabitReceipt, InboundEvent, KIND_HABITS, SideEffectAttempt, bundle_db_path,
};
use ouro_cli::{EXIT_DONE, EXIT_FINDINGS, Output, run};
use ouro_daemon::imessage_health::codes;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Cursor, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

/// A loopback `/health` that answers every request with `body` until `serves` requests are
/// answered or a few seconds pass. Joining it returns how many requests it answered.
fn spawn_health(
    status: &'static str,
    body: Value,
    serves: usize,
) -> (u16, std::thread::JoinHandle<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let body = body.to_string();
    let handle = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut served = 0;
        while served < serves && Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            assert!(request.starts_with("GET /health "), "{request}");
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
            served += 1;
        }
        served
    });
    (port, handle)
}

fn ahp_report(ok: bool, host_connected: bool, failed_frames: u64, problem: Option<&str>) -> Value {
    json!({
        "ok": ok,
        "connected": true,
        "clients": 1,
        "host_connected": host_connected,
        "active_sessions": 1,
        "last_turn_ms": 1_765_584_000_000_u64,
        "failed_frames": failed_frames,
        "paused": false,
        "problem": problem,
    })
}

fn ahp_bundle(dir: &Path, name: &str, port: u16) -> PathBuf {
    bundle(
        dir,
        name,
        json!({
            "cli": {"enabled": true},
            "ahp": {"enabled": true, "listen": format!("127.0.0.1:{port}")},
        }),
    )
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
fn a_healthy_ahp_sense_passes_doctor_and_shows_its_counts_in_status() {
    let dir = tempfile::tempdir().unwrap();
    let (port, server) = spawn_health("200 OK", ahp_report(true, true, 0, None), 3);
    let root = ahp_bundle(dir.path(), "calm", port);
    let b = root.to_str().unwrap();

    let doctor = call(&["doctor", "--bundle", b, "--json"]);
    assert_eq!(doctor.exit, EXIT_DONE, "{}", doctor.stdout);
    let v = json_of(&doctor);
    assert_eq!(v["data"]["ok"], true);
    assert_eq!(check(&v, "ahp_sense_health"), Some(true));
    assert_eq!(check(&v, "runtime_self_healing"), Some(true));
    assert_eq!(v["data"]["summary"]["warning"], 0);
    assert_eq!(v["data"]["ahp_health"]["reachable"], true);
    assert_eq!(
        v["data"]["ahp_health"]["url"],
        format!("http://127.0.0.1:{port}/health")
    );
    let healing = &v["data"]["self_healing"];
    assert_eq!(healing["schema"], "ouro.self_healing.v1");
    assert_eq!(healing["healthy"], true);
    assert_eq!(healing["breaches"], json!([]));
    assert_eq!(healing["incomplete_turns"]["count"], 0);
    assert_eq!(
        healing["senses"]["ahp"],
        json!({
            "probed": true,
            "reachable": true,
            "ok": true,
            "host_connected": true,
            "clients": 1,
            "active_sessions": 1,
            "failed_frames": 0,
        })
    );
    assert!(
        v["postcondition"]["how"]
            .as_str()
            .unwrap()
            .contains("sense-ahp"),
        "{}",
        v["postcondition"]
    );

    let status = call(&["status", "--bundle", b, "--json"]);
    assert_eq!(status.exit, EXIT_DONE, "{}", status.stdout);
    let s = json_of(&status);
    assert_eq!(s["data"]["self_healing"]["healthy"], true);
    assert_eq!(s["data"]["self_healing"]["senses"]["ahp"]["clients"], 1);

    let text = call(&["status", "--bundle", b]);
    assert!(
        !text.stdout.contains("self-healing"),
        "a healthy status stays quiet: {}",
        text.stdout
    );
    assert_eq!(
        server.join().unwrap(),
        3,
        "doctor and each status probe sense-ahp once"
    );
}

#[test]
fn doctor_warns_when_sense_ahp_loses_the_daemon_and_refuses_frames() {
    let dir = tempfile::tempdir().unwrap();
    let report = ahp_report(false, false, 3, Some("not connected to the Ouroboros host"));
    let (port, server) = spawn_health("503 Service Unavailable", report, 1);
    let root = ahp_bundle(dir.path(), "cut-off", port);
    let b = root.to_str().unwrap();

    let doctor = call(&["doctor", "--bundle", b, "--json"]);
    assert_eq!(server.join().unwrap(), 1, "doctor probes sense-ahp once");
    assert_eq!(doctor.exit, EXIT_FINDINGS, "{}", doctor.stdout);
    let v = json_of(&doctor);
    assert_eq!(v["data"]["ok"], false);
    assert_eq!(check(&v, "ahp_sense_health"), Some(false));
    assert_eq!(check(&v, "runtime_self_healing"), Some(true));

    let cut_off = diagnostic(&v, codes::AHP_SENSE_DISCONNECTED);
    assert_eq!(cut_off["severity"], "warning");
    assert_eq!(cut_off["actor"], "agent-runnable");
    let repair = cut_off["repair"].as_str().unwrap();
    assert!(
        repair.contains(&format!("ouro-v2 up --bundle {b}")),
        "{repair}"
    );
    assert!(
        repair.contains(&format!("--listen 127.0.0.1:{port}")),
        "{repair}"
    );
    // Built with `join` so the expected path carries the platform's separator.
    let socket = root.join("state").join("sense.sock");
    assert!(
        repair.contains(&format!("--sense-socket {}", socket.display())),
        "{repair}"
    );

    let frames = diagnostic(&v, codes::AHP_FRAMES_FAILING);
    assert_eq!(frames["actor"], "agent-runnable");
    assert!(
        frames["message"]
            .as_str()
            .unwrap()
            .contains("refused 3 message(s)"),
        "{frames}"
    );
    assert!(
        !codes_of(&v).contains(&codes::AHP_SENSE_UNHEALTHY.to_string()),
        "a sense cut off from the daemon is reported once, as disconnected"
    );
    assert_eq!(
        v["data"]["self_healing"]["breaches"],
        json!([codes::AHP_SENSE_DISCONNECTED, codes::AHP_FRAMES_FAILING])
    );
    assert_eq!(
        v["data"]["self_healing"]["senses"]["ahp"]["failed_frames"],
        3
    );
    assert_eq!(v["data"]["summary"]["warning"], 2);
}

#[test]
fn doctor_warns_when_nothing_answers_at_the_ahp_address() {
    let dir = tempfile::tempdir().unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let root = ahp_bundle(dir.path(), "silent", port);
    let b = root.to_str().unwrap();

    let doctor = call(&["doctor", "--bundle", b, "--json"]);
    assert_eq!(doctor.exit, EXIT_FINDINGS, "{}", doctor.stdout);
    let v = json_of(&doctor);
    assert_eq!(check(&v, "ahp_sense_health"), Some(false));
    let unreachable = diagnostic(&v, codes::AHP_SENSE_UNREACHABLE);
    assert!(
        unreachable["message"]
            .as_str()
            .unwrap()
            .contains("could not connect"),
        "{unreachable}"
    );
    let state_file = root
        .join("state")
        .join("senses")
        .join("ahp")
        .join("state.json");
    assert!(
        unreachable["repair"]
            .as_str()
            .unwrap()
            .contains(&format!("--state-file {}", state_file.display())),
        "{unreachable}"
    );
    assert_eq!(v["data"]["ahp_health"]["reachable"], false);
    assert_eq!(
        v["data"]["self_healing"]["senses"]["ahp"],
        json!({"probed": true, "reachable": false})
    );

    let text = call(&["doctor", "--bundle", b]);
    assert_eq!(text.exit, EXIT_FINDINGS);
    assert!(
        text.stdout
            .contains("[warning] ahp_sense_unreachable: sense-ahp did not answer"),
        "{}",
        text.stdout
    );
}

#[test]
fn an_ahp_sense_with_no_fixed_address_gets_an_info_and_a_disabled_one_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let bare = bundle(
        dir.path(),
        "bare",
        json!({"cli": {"enabled": true}, "ahp": {"enabled": true}}),
    );
    let doctor = call(&["doctor", "--bundle", bare.to_str().unwrap(), "--json"]);
    assert_eq!(
        doctor.exit, EXIT_DONE,
        "an Info is not a finding: {}",
        doctor.stdout
    );
    let v = json_of(&doctor);
    let info = diagnostic(&v, codes::AHP_HEALTH_UNCONFIGURED);
    assert_eq!(info["severity"], "info");
    assert!(
        info["repair"]
            .as_str()
            .unwrap()
            .contains("senses.ahp.listen"),
        "{info}"
    );
    assert_eq!(check(&v, "ahp_sense_health"), None);
    assert_eq!(v["data"]["ahp_health"], json!({"probed": false}));
    assert_eq!(
        v["data"]["self_healing"]["senses"]["ahp"],
        json!({"probed": false})
    );

    let off = bundle(
        dir.path(),
        "off",
        json!({"cli": {"enabled": true}, "ahp": {"enabled": false, "listen": "127.0.0.1:9"}}),
    );
    let v = json_of(&call(&[
        "doctor",
        "--bundle",
        off.to_str().unwrap(),
        "--json",
    ]));
    assert!(v["data"].get("ahp_health").is_none(), "{v}");
    assert_eq!(v["data"]["self_healing"]["senses"]["ahp"], Value::Null);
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
            .contains(&format!("ouro-v2 down --bundle {b}")),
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
        s["next"][0]["command"], "ouro-v2 doctor --json",
        "{}",
        s["next"]
    );
    assert!(!status.stdout.contains(PLANTED), "{}", status.stdout);

    let text = call(&["status", "--bundle", b]);
    assert!(
        text.stdout.lines().any(|line| line
            == "  self-healing: 1 stuck sense turn(s), 1 send(s) without a receipt; `ouro-v2 doctor` says how to repair it"),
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
    assert_eq!(doctor.exit, EXIT_DONE, "{}", doctor.stdout);
    let v = json_of(&doctor);
    let healing = &v["data"]["self_healing"];
    assert_eq!(healing["healthy"], true);
    assert_eq!(healing["incomplete_turns"]["count"], 0);
    assert_eq!(healing["incomplete_turns"]["oldest_age_ms"], Value::Null);
    assert_eq!(healing["unresolved_outbound_sends"]["count"], 0);
    assert_eq!(healing["repeated_habit_failures"]["count"], 0);
    assert_eq!(healing["rejected_webhooks"], Value::Null);
    assert_eq!(healing["senses"], json!({"imessage": null, "ahp": null}));

    let s = json_of(&call(&["status", "--bundle", b, "--json"]));
    assert_eq!(s["data"]["self_healing"]["healthy"], true);
    assert_eq!(
        s["next"][0]["command"], "ouro-v2 run-turn --message <text> --json",
        "a healthy, ready agent is pointed at its work"
    );
}
