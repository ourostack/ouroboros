#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! `ouro-v2 doctor` and `ouro-v2 status` on sense-mail's and sense-a2a's loopback `/health`:
//! healthy, cut off from the daemon, failing mailbox reads and sends, refusing requests from
//! other agents, not answering, answering with something else, enabled with no address to
//! probe, and disabled. Every server here is a mock on `127.0.0.1`; nothing leaves the machine.

use ouro_daemon::Daemon;
use ouro_daemon::imessage_health::{
    A2aLive, MailLive, RuntimeCounters, SelfHealingScorecard, SelfHealingThresholds, SenseCheck,
    codes, extend_doctor, probe_a2a_health, probe_mail_health, resolve_a2a_health_url,
    resolve_mail_health_url, self_healing_scorecard,
};
use ouro_mind::Bundle;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// A synthetic vault value: it must never reach doctor's output.
const VAULT: &str = "synthetic-vault-secret-0451";
const TIMEOUT: Duration = Duration::from_millis(500);
const AT_MS: u64 = 1_765_584_000_000;

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn bundle(dir: &Path, senses: Value) -> PathBuf {
    let root = dir.join("mailbot.ouro");
    write(
        &root,
        "agent.json",
        &json!({
            "name": "mailbot",
            "outward": {"provider": "synthetic", "model": "m1"},
            "inner": {"provider": "synthetic", "model": "m1"},
            "senses": senses,
        })
        .to_string(),
    );
    write(&root, "psyche/SOUL.md", "I keep promises.");
    root
}

/// sense-mail with `/health` at `mail_listen` and sense-a2a listening at `a2a_listen`.
fn senses_at(mail_listen: &str, a2a_listen: &str) -> Value {
    json!({
        "cli": {"enabled": true},
        "mail": {"enabled": true, "health_listen": mail_listen},
        "a2a": {"enabled": true, "listen": a2a_listen},
    })
}

/// A loopback `/health` that answers each request with `status` and `body` until it has
/// answered `serves` requests or ten seconds pass. Joining it returns each request's head.
fn spawn_health(
    status: &'static str,
    body: &str,
    serves: usize,
) -> (u16, JoinHandle<Vec<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let body = body.to_string();
    let handle = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut heads = Vec::new();
        while heads.len() < serves && Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                head.push(line.trim_end().to_string());
            }
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
            heads.push(head);
        }
        heads
    });
    (port, handle)
}

/// A loopback port nothing listens on.
fn closed_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn doctor(daemon: &Daemon) -> Value {
    let mut report = daemon.doctor();
    extend_doctor(daemon, &mut report);
    report
}

fn diagnostic<'a>(doctor: &'a Value, code: &str) -> &'a Value {
    doctor["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == code)
        .unwrap_or_else(|| panic!("no {code} in {doctor}"))
}

/// The codes doctor raised for one sense, by their prefix (`mail_` or `a2a_`), in order.
fn codes_of(doctor: &Value, prefix: &str) -> Vec<String> {
    doctor["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["code"].as_str())
        .filter(|code| code.starts_with(prefix))
        .map(str::to_string)
        .collect()
}

fn check(doctor: &Value, name: &str) -> Option<bool> {
    doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == name)
        .map(|c| c["ok"] == true)
}

/// sense-mail's `/health` body, with every key it serves.
fn mail_report(ok: bool, connected: bool, sends: u32, reads: u32, read_errors: u64) -> Value {
    json!({
        "ok": ok,
        "connected": connected,
        "consecutive_send_failures": sends,
        "last_success_ms": AT_MS,
        "last_failure_ms": null,
        "last_poll_ms": AT_MS,
        "last_inbound_ms": AT_MS,
        "poll_errors": read_errors,
        "consecutive_poll_failures": reads,
    })
}

/// sense-a2a's `/health` body, with every key it serves.
fn a2a_report(ok: bool, connected: bool, sends: u32, refused: u64) -> Value {
    json!({
        "ok": ok,
        "connected": connected,
        "registered_peers": 2,
        "consecutive_send_failures": sends,
        "last_success_ms": AT_MS,
        "last_failure_ms": null,
        "last_inbound_ms": AT_MS,
        "rejected_requests": refused,
        "last_rejection": null,
    })
}

/// sense-mail and sense-a2a answer `/health` only to a request that came from this machine
/// directly: a loopback Host, no Origin, and none of the headers a proxy adds.
fn assert_asked_as_this_machine(heads: Vec<Vec<String>>, port: u16) {
    for head in heads {
        assert_eq!(head[0], "GET /health HTTP/1.1");
        assert!(
            head[1..]
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&format!("host: 127.0.0.1:{port}"))),
            "{head:?}"
        );
        let names: Vec<String> = head[1..]
            .iter()
            .map(|h| h.split(':').next().unwrap().to_ascii_lowercase())
            .collect();
        for refused in [
            "origin",
            "forwarded",
            "x-forwarded-for",
            "x-forwarded-host",
            "x-forwarded-proto",
            "x-real-ip",
            "cf-connecting-ip",
            "true-client-ip",
        ] {
            assert!(!names.iter().any(|n| n == refused), "{head:?}");
        }
    }
}

#[test]
fn healthy_mail_and_a2a_senses_pass_doctor_and_show_their_counts_in_status() {
    let dir = tempfile::tempdir().unwrap();
    let mail_body = mail_report(true, true, 0, 0, 0).to_string();
    let (mail_port, mail) = spawn_health("200 OK", &mail_body, 2);
    let a2a_body = a2a_report(true, true, 0, 0).to_string();
    let (a2a_port, a2a) = spawn_health("200 OK", &a2a_body, 2);
    // sense-a2a listening on every address is asked on loopback.
    let root = bundle(
        dir.path(),
        senses_at(
            &format!("127.0.0.1:{mail_port}"),
            &format!("0.0.0.0:{a2a_port}"),
        ),
    );
    let daemon = Daemon::open(&root).unwrap();

    let v = doctor(&daemon);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(check(&v, "mail_sense_health"), Some(true));
    assert_eq!(check(&v, "a2a_sense_health"), Some(true));
    assert!(codes_of(&v, "mail_").is_empty(), "{v}");
    assert!(codes_of(&v, "a2a_").is_empty(), "{v}");
    assert_eq!(v["summary"]["warning"], 0);
    assert_eq!(
        v["mail_health"],
        json!({
            "probed": true,
            "url": format!("http://127.0.0.1:{mail_port}/health"),
            "reachable": true,
            "ok": true,
            "connected": true,
            "consecutive_send_failures": 0,
            "last_success_ms": AT_MS,
            "last_failure_ms": null,
            "last_poll_ms": AT_MS,
            "last_inbound_ms": AT_MS,
            "poll_errors": 0,
            "consecutive_poll_failures": 0,
        })
    );
    assert_eq!(
        v["a2a_health"],
        json!({
            "probed": true,
            "url": format!("http://127.0.0.1:{a2a_port}/health"),
            "reachable": true,
            "ok": true,
            "connected": true,
            "registered_peers": 2,
            "consecutive_send_failures": 0,
            "last_success_ms": AT_MS,
            "last_failure_ms": null,
            "last_inbound_ms": AT_MS,
            "rejected_requests": 0,
            "last_rejection": null,
        })
    );
    let senses = &v["self_healing"]["senses"];
    assert_eq!(
        senses["mail"],
        json!({
            "probed": true,
            "reachable": true,
            "ok": true,
            "connected": true,
            "consecutive_send_failures": 0,
            "consecutive_poll_failures": 0,
            "poll_errors": 0,
        })
    );
    assert_eq!(
        senses["a2a"],
        json!({
            "probed": true,
            "reachable": true,
            "ok": true,
            "connected": true,
            "registered_peers": 2,
            "rejected_requests": 0,
            "consecutive_send_failures": 0,
        })
    );
    assert_eq!(v["self_healing"]["schema"], "ouro.self_healing.v1");
    assert_eq!(v["self_healing"]["breaches"], json!([]));

    let status = self_healing_scorecard(&daemon);
    assert!(status.healthy());
    assert_eq!(status.summary(), "ok");
    assert_eq!(
        status.mail,
        SenseCheck::Live(MailLive {
            ok: true,
            connected: true,
            consecutive_send_failures: 0,
            consecutive_poll_failures: 0,
            poll_errors: 0,
        })
    );
    assert_eq!(
        status.a2a,
        SenseCheck::Live(A2aLive {
            ok: true,
            connected: true,
            registered_peers: 2,
            rejected_requests: 0,
            consecutive_send_failures: 0,
        })
    );

    let mail_heads = mail.join().unwrap();
    assert_eq!(mail_heads.len(), 2);
    assert_asked_as_this_machine(mail_heads, mail_port);
    let a2a_heads = a2a.join().unwrap();
    assert_eq!(a2a_heads.len(), 2);
    assert_asked_as_this_machine(a2a_heads, a2a_port);
}

#[test]
fn a_cut_off_mail_sense_failing_reads_and_sends_gives_three_warnings() {
    let dir = tempfile::tempdir().unwrap();
    let body = mail_report(false, false, 2, 3, 5).to_string();
    let (port, server) = spawn_health("503 Service Unavailable", &body, 2);
    let root = bundle(
        dir.path(),
        json!({
            "cli": {"enabled": true},
            "mail": {"enabled": true, "healthUrl": format!("http://127.0.0.1:{port}/health")},
        }),
    );
    let daemon = Daemon::open(&root).unwrap();

    let v = doctor(&daemon);
    assert_eq!(v["ok"], false);
    assert_eq!(check(&v, "mail_sense_health"), Some(false));
    assert_eq!(check(&v, "a2a_sense_health"), None);
    assert_eq!(
        codes_of(&v, "mail_"),
        [
            codes::MAIL_SENSE_DISCONNECTED,
            codes::MAIL_POLL_FAILING,
            codes::MAIL_SEND_FAILING
        ]
    );
    assert_eq!(v["summary"]["warning"], 3);
    for code in codes_of(&v, "mail_") {
        let d = diagnostic(&v, &code);
        assert_eq!(d["severity"], "warning");
        assert_eq!(d["actor"], "agent-runnable");
    }

    let cut_off = diagnostic(&v, codes::MAIL_SENSE_DISCONNECTED);
    let repair = cut_off["repair"].as_str().unwrap();
    let state = root.join("state");
    for expected in [
        format!("`ouro-v2 up --bundle {}`", root.display()),
        format!("--sense-socket {}", state.join("sense.sock").display()),
        format!(
            "--token-file {}",
            state.join("sense-tokens").join("mail.token").display()
        ),
        format!("--health-listen 127.0.0.1:{port}`"),
    ] {
        assert!(repair.contains(&expected), "{expected} not in {repair}");
    }

    let reads = diagnostic(&v, codes::MAIL_POLL_FAILING);
    let message = reads["message"].as_str().unwrap();
    assert!(
        message.contains("failed its last 3 mailbox read(s) in a row (5 since it started)"),
        "{message}"
    );
    assert!(
        reads["repair"]
            .as_str()
            .unwrap()
            .contains("`--api-token-file`"),
        "{reads}"
    );
    let sends = diagnostic(&v, codes::MAIL_SEND_FAILING);
    assert!(
        sends["message"]
            .as_str()
            .unwrap()
            .contains("2 consecutive outbound send failure(s)"),
        "{sends}"
    );

    assert_eq!(
        v["self_healing"]["breaches"],
        json!([
            codes::MAIL_SENSE_DISCONNECTED,
            codes::MAIL_POLL_FAILING,
            codes::MAIL_SEND_FAILING
        ])
    );
    assert_eq!(v["self_healing"]["healthy"], false);
    assert!(v["self_healing"]["senses"].get("a2a").is_none());
    let status = self_healing_scorecard(&daemon);
    assert_eq!(
        status.summary(),
        "sense-mail not connected to the daemon, 3 failed mailbox read(s) in a row, 2 failed mail send(s) in a row"
    );
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
fn an_a2a_sense_refusing_requests_and_failing_sends_gives_redacted_warnings() {
    let dir = tempfile::tempdir().unwrap();
    let mut body = a2a_report(false, true, 2, 3);
    body["last_rejection"] = json!({
        "status": 401,
        "path": format!("/a2a/{VAULT}?token=SECRET-QUERY-TOKEN"),
        "reason": "unseal_failed",
        "at_ms": AT_MS,
    });
    let (port, server) = spawn_health("503 Service Unavailable", &body.to_string(), 2);
    let root = bundle(
        dir.path(),
        json!({
            "cli": {"enabled": true},
            "a2a": {"enabled": true, "listen": format!("127.0.0.1:{port}")},
        }),
    );
    let daemon = Daemon::open(&root).unwrap();
    daemon.redactor().add_vault_value(VAULT);

    let v = doctor(&daemon);
    assert_eq!(v["ok"], false);
    assert_eq!(check(&v, "a2a_sense_health"), Some(false));
    assert_eq!(
        codes_of(&v, "a2a_"),
        [codes::A2A_REQUESTS_REJECTED, codes::A2A_SEND_FAILING]
    );
    assert_eq!(v["summary"]["warning"], 2);

    let refused = diagnostic(&v, codes::A2A_REQUESTS_REJECTED);
    assert_eq!(refused["actor"], "agent-runnable");
    let message = refused["message"].as_str().unwrap();
    assert!(
        message.contains(&format!(
            "refused 3 request(s) from other agents; the last: HTTP 401 on `/a2a/[REDACTED:vault]` (unseal_failed) at {AT_MS}ms"
        )),
        "{message}"
    );
    let repair = refused["repair"].as_str().unwrap();
    assert!(repair.contains("`sense-a2a identity --json`"), "{repair}");
    assert!(repair.contains("run doctor again"), "{repair}");

    let sends = diagnostic(&v, codes::A2A_SEND_FAILING);
    assert!(
        sends["message"]
            .as_str()
            .unwrap()
            .contains("2 consecutive failed send(s) to other agents (2 agent(s) it can message)"),
        "{sends}"
    );
    let peers = root
        .join("state")
        .join("senses")
        .join("a2a")
        .join("peers.json");
    assert!(
        sends["repair"]
            .as_str()
            .unwrap()
            .contains(&peers.display().to_string()),
        "{sends}"
    );

    assert_eq!(
        v["a2a_health"]["last_rejection"]["path"],
        "/a2a/[REDACTED:vault]"
    );
    let text = v.to_string();
    assert!(!text.contains(VAULT), "{text}");
    assert!(!text.contains("SECRET-QUERY-TOKEN"), "{text}");
    assert!(text.contains("[REDACTED:vault]"), "{text}");

    assert_eq!(
        v["self_healing"]["breaches"],
        json!([codes::A2A_REQUESTS_REJECTED, codes::A2A_SEND_FAILING])
    );
    let status = self_healing_scorecard(&daemon);
    assert_eq!(
        status.summary(),
        "3 rejected A2A request(s), 2 failed A2A send(s) in a row"
    );
    let status_json = status.to_json().to_string();
    assert!(!status_json.contains("/a2a/"), "counts only: {status_json}");
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
fn nothing_answering_warns_with_the_commands_that_start_them() {
    let dir = tempfile::tempdir().unwrap();
    let (mail_port, a2a_port) = (closed_port(), closed_port());
    let root = bundle(
        dir.path(),
        senses_at(
            &format!("127.0.0.1:{mail_port}"),
            &format!("0.0.0.0:{a2a_port}"),
        ),
    );
    let daemon = Daemon::open(&root).unwrap();

    let v = doctor(&daemon);
    assert_eq!(v["ok"], false);
    assert_eq!(check(&v, "mail_sense_health"), Some(false));
    assert_eq!(check(&v, "a2a_sense_health"), Some(false));
    assert_eq!(
        v["mail_health"],
        json!({
            "probed": true,
            "url": format!("http://127.0.0.1:{mail_port}/health"),
            "reachable": false,
            "reason": "could not connect",
        })
    );
    assert_eq!(
        v["a2a_health"],
        json!({
            "probed": true,
            "url": format!("http://127.0.0.1:{a2a_port}/health"),
            "reachable": false,
            "reason": "could not connect",
        })
    );

    let state = root.join("state");
    let up = format!("`ouro-v2 up --bundle {}`", root.display());
    let socket = format!("--sense-socket {}", state.join("sense.sock").display());
    let mail = diagnostic(&v, codes::MAIL_SENSE_UNREACHABLE);
    assert_eq!(mail["severity"], "warning");
    assert_eq!(mail["actor"], "agent-runnable");
    let repair = mail["repair"].as_str().unwrap();
    for expected in [
        up.clone(),
        socket.clone(),
        format!(
            "--token-file {}",
            state.join("sense-tokens").join("mail.token").display()
        ),
        format!("--health-listen 127.0.0.1:{mail_port}`"),
        "--sender-policies-file".to_string(),
        "--autonomy-policy-file".to_string(),
        "senses.mail.health_listen".to_string(),
    ] {
        assert!(repair.contains(&expected), "{expected} not in {repair}");
    }

    let a2a = diagnostic(&v, codes::A2A_SENSE_UNREACHABLE);
    assert_eq!(a2a["severity"], "warning");
    assert_eq!(a2a["actor"], "agent-runnable");
    let repair = a2a["repair"].as_str().unwrap();
    for expected in [
        up,
        socket,
        format!(
            "--token-file {}",
            state.join("sense-tokens").join("a2a.token").display()
        ),
        format!("--listen 0.0.0.0:{a2a_port} "),
        format!(
            "--seen-dir {}",
            state.join("senses").join("a2a").join("seen").display()
        ),
        "senses.a2a.listen".to_string(),
    ] {
        assert!(repair.contains(&expected), "{expected} not in {repair}");
    }

    assert_eq!(
        v["self_healing"]["senses"]["mail"],
        json!({"probed": true, "reachable": false})
    );
    assert_eq!(
        v["self_healing"]["senses"]["a2a"],
        json!({"probed": true, "reachable": false})
    );
    assert_eq!(
        v["self_healing"]["breaches"],
        json!([codes::MAIL_SENSE_UNREACHABLE, codes::A2A_SENSE_UNREACHABLE])
    );
    assert_eq!(
        self_healing_scorecard(&daemon).summary(),
        "sense-mail unreachable, sense-a2a unreachable"
    );
}

#[test]
fn an_answer_that_is_not_their_report_is_unreachable_and_says_what_it_said() {
    // A proxy in front of the address gets sense-mail's own refusal; something else entirely
    // answers at sense-a2a's.
    let refusal = json!({"ok": false, "problem": "GET /health answers loopback callers only"});
    let (mail_port, mail) = spawn_health("403 Forbidden", &refusal.to_string(), 1);
    let teams_like = json!({"ok": true, "consecutive_send_failures": 0});
    let (a2a_port, a2a) = spawn_health("200 OK", &teams_like.to_string(), 1);
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(
        dir.path(),
        senses_at(
            &format!("127.0.0.1:{mail_port}"),
            &format!("127.0.0.1:{a2a_port}"),
        ),
    );

    let v = doctor(&Daemon::open(&root).unwrap());
    assert_eq!(
        v["mail_health"]["reason"],
        "something answered, but not with sense-mail's health report (it said: GET /health answers loopback callers only)"
    );
    assert_eq!(
        v["a2a_health"]["reason"],
        "something answered, but not with sense-a2a's health report"
    );
    assert_eq!(codes_of(&v, "mail_"), [codes::MAIL_SENSE_UNREACHABLE]);
    assert_eq!(codes_of(&v, "a2a_"), [codes::A2A_SENSE_UNREACHABLE]);
    assert_eq!(mail.join().unwrap().len(), 1);
    assert_eq!(a2a.join().unwrap().len(), 1);

    // A report missing a field it always sends is not its report either.
    let mut no_link = mail_report(true, true, 0, 0, 0);
    no_link.as_object_mut().unwrap().remove("connected");
    let (port, server) = spawn_health("200 OK", &no_link.to_string(), 1);
    assert_eq!(
        probe_mail_health(&format!("http://127.0.0.1:{port}/health"), TIMEOUT).unwrap_err(),
        "something answered, but not with sense-mail's health report"
    );
    server.join().unwrap();
    let mut no_peers = a2a_report(true, true, 0, 0);
    no_peers.as_object_mut().unwrap().remove("registered_peers");
    let (port, server) = spawn_health("200 OK", &no_peers.to_string(), 1);
    assert_eq!(
        probe_a2a_health(&format!("http://127.0.0.1:{port}/health"), TIMEOUT).unwrap_err(),
        "something answered, but not with sense-a2a's health report"
    );
    server.join().unwrap();

    for probe in [
        probe_mail_health("http://10.0.0.5:18795/health", TIMEOUT).map(|_| ()),
        probe_a2a_health("https://127.0.0.1:8796/health", TIMEOUT).map(|_| ()),
    ] {
        assert_eq!(probe.unwrap_err(), "not a loopback http:// address");
    }
}

#[test]
fn enabled_senses_with_no_address_here_are_an_info_not_a_failure() {
    for (mail, a2a) in [
        (json!({"enabled": true}), json!({"enabled": true})),
        (
            json!({"enabled": true, "health_listen": "10.1.2.3:18795"}),
            json!({"enabled": true, "listen": "10.1.2.3:8796"}),
        ),
        (
            json!({"enabled": true, "health_listen": "127.0.0.1:0"}),
            json!({"enabled": true, "listen": "127.0.0.1:0"}),
        ),
        (
            json!({"enabled": true, "listen": "127.0.0.1:18795"}),
            json!({"enabled": true, "health_listen": "127.0.0.1:8796"}),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(
            dir.path(),
            json!({"cli": {"enabled": true}, "mail": mail, "a2a": a2a}),
        );
        let loaded = Bundle::load(&root).unwrap();
        assert_eq!(resolve_mail_health_url(&loaded), None, "{mail}");
        assert_eq!(resolve_a2a_health_url(&loaded), None, "{a2a}");
        let daemon = Daemon::open(&root).unwrap();

        let v = doctor(&daemon);
        assert_eq!(v["ok"], true, "{mail} {a2a}: {v}");
        assert_eq!(check(&v, "mail_sense_health"), None);
        assert_eq!(check(&v, "a2a_sense_health"), None);
        for (code, setting) in [
            (codes::MAIL_HEALTH_UNCONFIGURED, "senses.mail.health_listen"),
            (codes::A2A_HEALTH_UNCONFIGURED, "senses.a2a.listen"),
        ] {
            let info = diagnostic(&v, code);
            assert_eq!(info["severity"], "info");
            assert_eq!(info["actor"], "agent-runnable");
            assert!(info["repair"].as_str().unwrap().contains(setting), "{info}");
        }
        assert_eq!(v["mail_health"], json!({"probed": false}));
        assert_eq!(v["a2a_health"], json!({"probed": false}));
        assert_eq!(
            v["self_healing"]["senses"]["mail"],
            json!({"probed": false})
        );
        assert_eq!(v["self_healing"]["senses"]["a2a"], json!({"probed": false}));
        let status = self_healing_scorecard(&daemon);
        assert!(status.healthy());
        assert_eq!(status.mail, SenseCheck::NotProbed);
        assert_eq!(status.a2a, SenseCheck::NotProbed);
    }
}

#[test]
fn disabled_senses_are_not_probed_and_leave_the_scorecard_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let (mail_port, a2a_port) = (closed_port(), closed_port());
    let root = bundle(
        dir.path(),
        json!({
            "cli": {"enabled": true},
            "mail": {"enabled": false, "health_listen": format!("127.0.0.1:{mail_port}")},
            "a2a": {"enabled": false, "listen": format!("127.0.0.1:{a2a_port}")},
        }),
    );
    let daemon = Daemon::open(&root).unwrap();

    let v = doctor(&daemon);
    assert_eq!(v["ok"], true, "{v}");
    assert!(v.get("mail_health").is_none(), "{v}");
    assert!(v.get("a2a_health").is_none(), "{v}");
    assert_eq!(check(&v, "mail_sense_health"), None);
    assert_eq!(check(&v, "a2a_sense_health"), None);
    assert!(codes_of(&v, "mail_").is_empty());
    assert!(codes_of(&v, "a2a_").is_empty());
    assert_eq!(
        v["self_healing"]["senses"],
        json!({"imessage": null, "ahp": null})
    );
    let status = self_healing_scorecard(&daemon);
    assert_eq!(status.mail, SenseCheck::Off);
    assert_eq!(status.a2a, SenseCheck::Off);

    // A scorecard built without them leaves them out of its JSON too.
    let card = SelfHealingScorecard::new(
        AT_MS,
        SelfHealingThresholds::default(),
        RuntimeCounters::default(),
        SenseCheck::Off,
        SenseCheck::Off,
        &[],
    );
    assert_eq!(
        card.to_json()["senses"],
        json!({"imessage": null, "ahp": null})
    );
}
