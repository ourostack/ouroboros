#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! `ouro-v2 doctor` and `ouro-v2 status` on sense-teams' loopback `/health`: healthy, cut off
//! from the daemon, refusing webhooks, failing sends, not answering, answering with something
//! else, enabled with no address to probe, and disabled. Every server here is a mock on
//! `127.0.0.1`; nothing leaves the machine.

use ouro_core::redact::SecretRedactor;
use ouro_daemon::Daemon;
use ouro_daemon::imessage_health::{
    RuntimeCounters, SelfHealingScorecard, SelfHealingThresholds, SenseCheck, TeamsHealthSnapshot,
    TeamsLive, TeamsProbe, WebhookRejection, build_teams_report, codes, extend_doctor,
    probe_teams_health, resolve_teams_health_url, self_healing_scorecard,
};
use ouro_mind::{Bundle, Diagnostic, RepairActor, Severity};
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
    let root = dir.join("teamsbot.ouro");
    write(
        &root,
        "agent.json",
        &json!({
            "name": "teamsbot",
            "outward": {"provider": "synthetic", "model": "m1"},
            "inner": {"provider": "synthetic", "model": "m1"},
            "senses": senses,
        })
        .to_string(),
    );
    write(&root, "psyche/SOUL.md", "I keep promises.");
    root
}

fn teams_at(listen: &str) -> Value {
    json!({"cli": {"enabled": true}, "teams": {"enabled": true, "listen": listen}})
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
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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

fn teams_codes(doctor: &Value) -> Vec<String> {
    doctor["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["code"].as_str())
        .filter(|code| code.starts_with("teams_"))
        .map(str::to_string)
        .collect()
}

fn teams_check(doctor: &Value) -> Option<bool> {
    doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == "teams_sense_health")
        .map(|c| c["ok"] == true)
}

/// sense-teams' `/health` body, as it serves it since it reports its link and webhook refusals.
fn report(ok: bool, connected: bool, failures: u32, rejected: u64) -> Value {
    json!({
        "ok": ok,
        "connected": connected,
        "persisted_routes": 3,
        "consecutive_send_failures": failures,
        "last_success_ms": AT_MS,
        "last_inbound_ms": AT_MS,
        "rejected_webhooks": rejected,
        "last_webhook_rejection": null,
    })
}

#[test]
fn a_healthy_sense_teams_passes_doctor_and_shows_its_counts_in_status() {
    let dir = tempfile::tempdir().unwrap();
    let (port, server) = spawn_health("200 OK", &report(true, true, 0, 0).to_string(), 2);
    let root = bundle(dir.path(), teams_at(&format!("127.0.0.1:{port}")));
    let daemon = Daemon::open(&root).unwrap();

    let v = doctor(&daemon);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(teams_check(&v), Some(true));
    assert!(teams_codes(&v).is_empty(), "{v}");
    assert_eq!(v["summary"]["warning"], 0);
    let health = &v["teams_health"];
    assert_eq!(health["url"], format!("http://127.0.0.1:{port}/health"));
    assert_eq!(health["reachable"], true);
    assert_eq!(health["connected"], true);
    assert_eq!(health["persisted_routes"], 3);
    assert_eq!(health["last_inbound_ms"], AT_MS);
    assert_eq!(health["last_webhook_rejection"], Value::Null);
    assert_eq!(
        v["self_healing"]["senses"]["teams"],
        json!({
            "probed": true,
            "reachable": true,
            "ok": true,
            "connected": true,
            "persisted_routes": 3,
            "rejected_webhooks": 0,
            "consecutive_send_failures": 0,
        })
    );

    let status = self_healing_scorecard(&daemon);
    assert!(status.healthy());
    assert_eq!(status.summary(), "ok");
    assert_eq!(status.to_json()["senses"]["teams"]["persisted_routes"], 3);

    // sense-teams answers `/health` only to a request that came from this machine directly:
    // a loopback Host, no Origin, and none of the headers a proxy adds.
    let heads = server.join().unwrap();
    assert_eq!(heads.len(), 2);
    for head in heads {
        assert_eq!(head[0], "GET /health HTTP/1.1");
        let names: Vec<String> = head[1..]
            .iter()
            .map(|h| h.split(':').next().unwrap().to_ascii_lowercase())
            .collect();
        assert!(
            head[1..]
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&format!("host: 127.0.0.1:{port}"))),
            "{head:?}"
        );
        for refused in [
            "origin",
            "forwarded",
            "x-forwarded-for",
            "x-forwarded-host",
            "x-forwarded-proto",
            "x-real-ip",
        ] {
            assert!(!names.iter().any(|n| n == refused), "{head:?}");
        }
    }
}

#[test]
fn a_cut_off_sense_teams_refusing_webhooks_and_failing_sends_gives_three_redacted_warnings() {
    let dir = tempfile::tempdir().unwrap();
    let mut body = report(false, false, 2, 4);
    body["last_error"] = json!(format!(
        "token request failed: 401 from https://login.microsoftonline.com/t/oauth2/v2.0/token?token=SECRET-QUERY-TOKEN with {VAULT}"
    ));
    body["last_failure_ms"] = json!(AT_MS);
    body["last_webhook_rejection"] = json!({
        "status": 401,
        "path": "/api/messages?token=SECRET-QUERY-TOKEN",
        "reason": format!("unauthorized: audience is not {VAULT}"),
        "at_ms": AT_MS,
    });
    let (port, server) = spawn_health("503 Service Unavailable", &body.to_string(), 2);
    let root = bundle(dir.path(), teams_at(&format!("127.0.0.1:{port}")));
    let daemon = Daemon::open(&root).unwrap();
    daemon.redactor().add_vault_value(VAULT);

    let v = doctor(&daemon);
    assert_eq!(v["ok"], false);
    assert_eq!(teams_check(&v), Some(false));
    assert_eq!(
        teams_codes(&v),
        [
            codes::TEAMS_SENSE_DISCONNECTED,
            codes::TEAMS_WEBHOOK_REJECTED,
            codes::TEAMS_SEND_FAILING
        ]
    );
    assert_eq!(v["summary"]["warning"], 3);
    for code in teams_codes(&v) {
        let d = diagnostic(&v, &code);
        assert_eq!(d["severity"], "warning");
        assert_eq!(d["actor"], "agent-runnable");
    }

    let cut_off = diagnostic(&v, codes::TEAMS_SENSE_DISCONNECTED);
    let repair = cut_off["repair"].as_str().unwrap();
    assert!(
        repair.contains(&format!("`ouro-v2 up --bundle {}`", root.display())),
        "{repair}"
    );
    assert!(
        repair.contains(&format!("--listen 127.0.0.1:{port} ")),
        "{repair}"
    );

    let refused = diagnostic(&v, codes::TEAMS_WEBHOOK_REJECTED);
    let message = refused["message"].as_str().unwrap();
    assert!(
        message.contains("refused 4 webhook request(s); the last: HTTP 401 on `/api/messages`"),
        "{message}"
    );
    assert!(
        refused["repair"].as_str().unwrap().contains("`--app-id`"),
        "{refused}"
    );

    let failing = diagnostic(&v, codes::TEAMS_SEND_FAILING);
    let message = failing["message"].as_str().unwrap();
    assert!(
        message
            .contains("2 consecutive outbound send failure(s); last error: token request failed"),
        "{message}"
    );
    assert!(
        failing["repair"]
            .as_str()
            .unwrap()
            .contains("login.microsoftonline.com"),
        "{failing}"
    );

    assert_eq!(
        v["teams_health"]["last_webhook_rejection"]["path"],
        "/api/messages"
    );
    let text = v.to_string();
    assert!(!text.contains(VAULT), "{text}");
    assert!(!text.contains("SECRET-QUERY-TOKEN"), "{text}");
    assert!(text.contains("[REDACTED:vault]"), "{text}");

    assert_eq!(
        v["self_healing"]["breaches"],
        json!([
            codes::TEAMS_SENSE_DISCONNECTED,
            codes::TEAMS_WEBHOOK_REJECTED,
            codes::TEAMS_SEND_FAILING
        ])
    );
    assert_eq!(v["self_healing"]["senses"]["teams"]["connected"], false);
    let status = self_healing_scorecard(&daemon);
    assert_eq!(
        status.summary(),
        "sense-teams not connected to the daemon, 4 rejected Teams webhook(s), 2 failed Teams send(s) in a row"
    );
    let status_json = status.to_json().to_string();
    assert!(
        !status_json.contains("token request failed"),
        "{status_json}"
    );
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
fn nothing_answering_at_the_listen_address_warns_with_the_command_that_starts_it() {
    let dir = tempfile::tempdir().unwrap();
    let port = closed_port();
    let root = bundle(dir.path(), teams_at(&format!("0.0.0.0:{port}")));
    let daemon = Daemon::open(&root).unwrap();

    let v = doctor(&daemon);
    assert_eq!(v["ok"], false);
    assert_eq!(teams_check(&v), Some(false));
    assert_eq!(
        v["teams_health"],
        json!({
            "probed": true,
            "url": format!("http://127.0.0.1:{port}/health"),
            "reachable": false,
            "reason": "could not connect",
        })
    );
    let d = diagnostic(&v, codes::TEAMS_SENSE_UNREACHABLE);
    assert_eq!(d["severity"], "warning");
    assert_eq!(d["actor"], "agent-runnable");
    let repair = d["repair"].as_str().unwrap();
    let state = root.join("state");
    for expected in [
        format!("`ouro-v2 up --bundle {}`", root.display()),
        format!("--sense-socket {}", state.join("sense.sock").display()),
        format!(
            "--token-file {}",
            state.join("sense-tokens").join("teams.token").display()
        ),
        format!("--listen 0.0.0.0:{port} "),
        format!(
            "--staging-dir {}",
            state.join("senses").join("teams-staging").display()
        ),
        "senses.teams.listen".to_string(),
    ] {
        assert!(repair.contains(&expected), "{expected} not in {repair}");
    }
    assert_eq!(
        v["self_healing"]["senses"]["teams"],
        json!({"probed": true, "reachable": false})
    );
    assert_eq!(
        v["self_healing"]["breaches"],
        json!([codes::TEAMS_SENSE_UNREACHABLE])
    );
    assert_eq!(
        self_healing_scorecard(&daemon).summary(),
        "sense-teams unreachable"
    );
}

#[test]
fn an_enabled_sense_teams_with_no_address_here_is_an_info_not_a_failure() {
    for settings in [
        json!({"enabled": true}),
        json!({"enabled": true, "listen": "10.1.2.3:3978"}),
        json!({"enabled": true, "listen": "127.0.0.1:0"}),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(
            dir.path(),
            json!({"cli": {"enabled": true}, "teams": settings}),
        );
        let daemon = Daemon::open(&root).unwrap();

        let v = doctor(&daemon);
        assert_eq!(v["ok"], true, "{settings}: {v}");
        assert_eq!(teams_check(&v), None);
        let info = diagnostic(&v, codes::TEAMS_HEALTH_UNCONFIGURED);
        assert_eq!(info["severity"], "info");
        assert_eq!(info["actor"], "agent-runnable");
        assert!(
            info["repair"]
                .as_str()
                .unwrap()
                .contains("senses.teams.listen")
        );
        assert_eq!(v["teams_health"], json!({"probed": false}));
        assert_eq!(
            v["self_healing"]["senses"]["teams"],
            json!({"probed": false})
        );
        assert!(self_healing_scorecard(&daemon).healthy());
    }
}

#[test]
fn a_disabled_sense_teams_is_not_probed_and_leaves_the_scorecard_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let port = closed_port();
    let root = bundle(
        dir.path(),
        json!({
            "cli": {"enabled": true},
            "teams": {"enabled": false, "listen": format!("127.0.0.1:{port}")},
        }),
    );
    let daemon = Daemon::open(&root).unwrap();

    let v = doctor(&daemon);
    assert_eq!(v["ok"], true, "{v}");
    assert!(v.get("teams_health").is_none(), "{v}");
    assert_eq!(teams_check(&v), None);
    assert!(teams_codes(&v).is_empty());
    assert_eq!(
        v["self_healing"]["senses"],
        json!({"imessage": null, "ahp": null})
    );
    assert_eq!(self_healing_scorecard(&daemon).teams, SenseCheck::Off);
}

#[test]
fn an_older_sense_teams_without_link_facts_is_judged_on_its_sends_alone() {
    // Before sense-teams reported its link and webhook refusals, `/health` held only the send
    // counters, so a missing `connected` is not a lost link.
    let dir = tempfile::tempdir().unwrap();
    let healthy = json!({"ok": true, "consecutive_send_failures": 0, "last_success_ms": AT_MS});
    let (port, server) = spawn_health("200 OK", &healthy.to_string(), 1);
    let root = bundle(dir.path(), teams_at(&format!("127.0.0.1:{port}")));
    let v = doctor(&Daemon::open(&root).unwrap());
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(teams_check(&v), Some(true));
    assert_eq!(v["teams_health"]["connected"], Value::Null);
    assert_eq!(v["teams_health"]["persisted_routes"], Value::Null);
    assert_eq!(v["teams_health"]["rejected_webhooks"], 0);
    assert_eq!(
        v["self_healing"]["senses"]["teams"]["connected"],
        Value::Null
    );
    assert_eq!(server.join().unwrap().len(), 1);

    let dir = tempfile::tempdir().unwrap();
    let failing = json!({"ok": false, "consecutive_send_failures": 3, "last_success_ms": null});
    let (port, server) = spawn_health("503 Service Unavailable", &failing.to_string(), 1);
    let root = bundle(dir.path(), teams_at(&format!("127.0.0.1:{port}")));
    let v = doctor(&Daemon::open(&root).unwrap());
    assert_eq!(v["ok"], false);
    assert_eq!(teams_codes(&v), [codes::TEAMS_SEND_FAILING]);
    let message = diagnostic(&v, codes::TEAMS_SEND_FAILING)["message"]
        .as_str()
        .unwrap();
    assert!(
        message.ends_with("has 3 consecutive outbound send failure(s)"),
        "{message}"
    );
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn an_answer_that_is_not_sense_teams_report_says_what_answered() {
    // What sense-teams answers a request that came through a proxy or from a web page.
    const LOCAL_ONLY: &str =
        r#"{"ok":false,"problem":"GET /health answers loopback callers only"}"#;
    let not_teams = "something answered, but not with sense-teams' health report";
    let cases = [
        (
            "403 Forbidden",
            LOCAL_ONLY,
            format!("{not_teams} (it said: GET /health answers loopback callers only)"),
        ),
        ("200 OK", r#"{"status":"up"}"#, not_teams.to_string()),
        (
            "200 OK",
            r#"{"ok":true,"consecutive_send_failures":0,"connected":"yes"}"#,
            not_teams.to_string(),
        ),
        ("200 OK", "hello", "the answer was not JSON".to_string()),
    ];
    for (status, body, reason) in cases {
        let (port, server) = spawn_health(status, body, 1);
        let url = format!("http://127.0.0.1:{port}/health");
        assert_eq!(probe_teams_health(&url, TIMEOUT), Err(reason), "{body}");
        assert_eq!(server.join().unwrap().len(), 1);
    }

    // Through doctor, the proxy's refusal points the repair at sense-teams' own address.
    let dir = tempfile::tempdir().unwrap();
    let (port, server) = spawn_health("403 Forbidden", LOCAL_ONLY, 1);
    let root = bundle(dir.path(), teams_at(&format!("127.0.0.1:{port}")));
    let v = doctor(&Daemon::open(&root).unwrap());
    let d = diagnostic(&v, codes::TEAMS_SENSE_UNREACHABLE);
    assert!(
        d["message"]
            .as_str()
            .unwrap()
            .contains("(it said: GET /health answers loopback callers only)"),
        "{d}"
    );
    assert!(
        d["repair"]
            .as_str()
            .unwrap()
            .contains("if a proxy or tunnel answers at this address"),
        "{d}"
    );
    assert_eq!(server.join().unwrap().len(), 1);
}

fn snapshot(rejected: u64, last: Option<u16>) -> TeamsHealthSnapshot {
    TeamsHealthSnapshot {
        ok: true,
        connected: Some(true),
        persisted_routes: Some(1),
        consecutive_send_failures: 0,
        last_error: None,
        last_failure_ms: None,
        last_success_ms: Some(AT_MS),
        last_inbound_ms: Some(AT_MS),
        rejected_webhooks: rejected,
        last_webhook_rejection: last.map(|status| WebhookRejection {
            status,
            path: "/api/messages".into(),
            reason: "refused".into(),
            at_ms: AT_MS,
        }),
    }
}

fn diagnostics_of(snapshot: TeamsHealthSnapshot) -> Vec<Diagnostic> {
    build_teams_report(
        Path::new("/b/teamsbot.ouro"),
        None,
        TeamsProbe::Reachable {
            url: "http://127.0.0.1:3978/health".into(),
            snapshot,
        },
        &SecretRedactor::new(),
    )
    .diagnostics
}

#[test]
fn each_refusal_status_points_at_its_own_fix() {
    let cases = [
        (Some(401), "`--app-id` is the Azure Bot's Microsoft App ID"),
        (Some(403), "`--allowed-tenant <tenant-id>`"),
        (
            Some(404),
            "`https://<public host>/api/messages`; a path Teams never uses",
        ),
        (Some(503), "login.botframework.com"),
        (Some(413), "only Teams posts to it"),
        (None, "only Teams posts to it"),
    ];
    for (status, fix) in cases {
        let found = diagnostics_of(snapshot(2, status));
        assert_eq!(found.len(), 1, "{status:?}: {found:?}");
        let d = &found[0];
        assert_eq!(d.code, codes::TEAMS_WEBHOOK_REJECTED);
        assert_eq!(d.severity, Severity::Warning);
        assert_eq!(d.actor, RepairActor::AgentRunnable);
        assert!(d.repair.contains(fix), "{status:?}: {}", d.repair);
        assert!(
            d.repair
                .ends_with("the count resets only when sense-teams restarts, so run doctor again to see whether it still rises"),
            "{}",
            d.repair
        );
        match status {
            Some(code) => assert!(
                d.message.ends_with(&format!(
                    "the last: HTTP {code} on `/api/messages` (refused) at {AT_MS}ms"
                )),
                "{}",
                d.message
            ),
            None => assert_eq!(
                d.message,
                "sense-teams at http://127.0.0.1:3978/health refused 2 webhook request(s)"
            ),
        }
    }
    assert!(diagnostics_of(snapshot(0, None)).is_empty());
}

#[test]
fn not_ok_with_its_link_up_and_its_sends_fine_is_unhealthy() {
    let mut s = snapshot(0, None);
    s.ok = false;
    let found = diagnostics_of(s);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].code, codes::TEAMS_SENSE_UNHEALTHY);
    assert_eq!(found[0].actor, RepairActor::AgentRunnable);
    // With no `listen` setting, the start command names the address that was probed.
    assert!(
        found[0]
            .repair
            .starts_with("restart sense-teams: `sense-teams ")
            && found[0].repair.contains("--listen 127.0.0.1:3978 ")
            && found[0].repair.contains("stderr"),
        "{}",
        found[0].repair
    );
}

#[test]
fn health_urls_come_from_the_teams_settings() {
    let cases = [
        (
            json!({"listen": "0.0.0.0:3978"}),
            Some("http://127.0.0.1:3978/health"),
        ),
        (
            json!({"listen": "[::]:3978"}),
            Some("http://[::1]:3978/health"),
        ),
        (
            json!({"listen": "127.0.0.1:3978"}),
            Some("http://127.0.0.1:3978/health"),
        ),
        (
            json!({"health_url": "http://localhost:4000/healthz", "listen": "0.0.0.0:3978"}),
            Some("http://localhost:4000/healthz"),
        ),
        (json!({"port": 3978}), Some("http://127.0.0.1:3978/health")),
        (json!({"listen": "10.1.2.3:3978"}), None),
        (json!({"listen": "0.0.0.0:0"}), None),
        (json!({}), None),
    ];
    for (settings, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let mut teams = settings.clone();
        teams["enabled"] = json!(true);
        let root = bundle(dir.path(), json!({"teams": teams}));
        let loaded = Bundle::load(&root).unwrap();
        assert_eq!(
            resolve_teams_health_url(&loaded).as_deref(),
            expected,
            "{settings}"
        );
    }
}

#[test]
fn the_scorecard_holds_teams_counts_only_when_given_them() {
    let warning = |code: &str| {
        Diagnostic::new(
            Severity::Warning,
            code,
            "m",
            RepairActor::AgentRunnable,
            "r",
        )
    };
    let found = [
        warning(codes::TEAMS_WEBHOOK_REJECTED),
        warning(codes::TEAMS_SEND_FAILING),
        warning(codes::TEAMS_SENSE_UNHEALTHY),
    ];
    let base = || {
        SelfHealingScorecard::new(
            AT_MS,
            SelfHealingThresholds::default(),
            RuntimeCounters::default(),
            SenseCheck::Off,
            SenseCheck::Off,
            &found,
        )
    };

    let off = base();
    assert_eq!(off.teams, SenseCheck::Off);
    assert!(off.to_json()["senses"].get("teams").is_none());
    assert_eq!(
        off.summary(),
        "0 rejected Teams webhook(s), 0 failed Teams send(s) in a row, sense-teams unhealthy"
    );

    let live = base().with_teams(SenseCheck::Live(TeamsLive {
        ok: false,
        connected: Some(true),
        persisted_routes: None,
        rejected_webhooks: 7,
        consecutive_send_failures: 5,
    }));
    assert_eq!(
        live.summary(),
        "7 rejected Teams webhook(s), 5 failed Teams send(s) in a row, sense-teams unhealthy"
    );
    assert_eq!(
        live.to_json()["senses"]["teams"],
        json!({
            "probed": true,
            "reachable": true,
            "ok": false,
            "connected": true,
            "persisted_routes": null,
            "rejected_webhooks": 7,
            "consecutive_send_failures": 5,
        })
    );
}
