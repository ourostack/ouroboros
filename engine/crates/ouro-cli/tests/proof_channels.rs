//! Proof for ourostack/ouroboros#4281, run once on a throwaway hosted Mac: real launchd, real login
//! keychain, real sense program. One Mac plays both computers, wiped in between, since a second
//! home folder has no login keychain.

use ouro_vault::stand_in::StandIn;
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PASSWORD: &str = "throwaway-password";
const PERSON: &str = "+15550199";

fn free() -> String {
    let at = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    at.local_addr().unwrap().to_string()
}

#[derive(Default)]
struct Seen {
    hooks: Vec<(u64, String)>,
    sent: Vec<String>,
    odd: Vec<String>,
}

fn bluebubbles() -> (String, Arc<Mutex<Seen>>) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.server_addr().to_ip().unwrap());
    let seen = Arc::new(Mutex::new(Seen::default()));
    let shared = seen.clone();
    std::thread::spawn(move || {
        for mut request in server.incoming_requests() {
            let mut body = String::new();
            let _ = request.as_reader().read_to_string(&mut body);
            let url = request.url().to_string();
            let path = url.split('?').next().unwrap().to_string();
            let given: Value = serde_json::from_str(&body).unwrap_or_default();
            let mut seen = shared.lock().unwrap();
            let method = request.method().as_str().to_string();
            let mut more = Value::Null;
            let data = match (method.as_str(), path.as_str()) {
                ("GET", "/api/v1/server/info") => json!({"private_api": true}),
                ("GET", "/api/v1/icloud/account") => json!({"active_alias": "twin@example.com"}),
                ("GET", "/api/v1/webhook") => {
                    let hooks = seen.hooks.iter();
                    json!(
                        hooks
                            .map(|(id, url)| json!({"id": id, "url": url}))
                            .collect::<Vec<_>>()
                    )
                }
                ("POST", "/api/v1/webhook") => {
                    let id = seen.hooks.len() as u64 + 1;
                    seen.hooks.push((id, given["url"].as_str().unwrap().into()));
                    json!({})
                }
                ("POST", "/api/v1/message/query") => {
                    more = json!({"offset": 0, "limit": given["limit"], "total": 0, "count": 0});
                    json!([])
                }
                ("POST", "/api/v1/message/text") => {
                    seen.sent
                        .push(given["message"].as_str().unwrap_or_default().into());
                    json!({"guid": format!("out-{}", seen.sent.len())})
                }
                _ => {
                    seen.odd.push(format!("{method} {path}"));
                    json!({"guid": "odd"})
                }
            };
            drop(seen);
            let answer = json!({"status": 200, "data": data, "metadata": more}).to_string();
            let _ = request.respond(tiny_http::Response::from_string(answer));
        }
    });
    (url, seen)
}

/// A model that always says `says`.
fn model(says: &Arc<Mutex<String>>) -> String {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.server_addr().to_ip().unwrap());
    let says = says.clone();
    std::thread::spawn(move || {
        for mut request in server.incoming_requests() {
            let mut body = String::new();
            let _ = request.as_reader().read_to_string(&mut body);
            let answer = if request.url().ends_with("/models") {
                json!({"data": [{"id": "new-model", "supported_endpoints": ["/chat/completions"]}]})
                    .to_string()
            } else {
                let said = says.lock().unwrap().clone();
                let said =
                    json!({"choices": [{"delta": {"content": said}, "finish_reason": "stop"}]});
                format!("data: {said}\n\ndata: [DONE]\n\n")
            };
            let kind = tiny_http::Header::from_bytes("content-type", "text/event-stream").unwrap();
            let _ = request.respond(tiny_http::Response::from_string(answer).with_header(kind));
        }
    });
    url
}

fn ran(command: &mut Command, input: &str) -> Output {
    let shown = format!("{command:?}");
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    let out = child.wait_with_output().unwrap();
    println!(
        "$ {shown}\n[{:?}] {}{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn v2(words: &[&str], input: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
    command
        .args(words)
        .env("OURO_VAULT_UNLOCK_STORE", "plaintext-file");
    ran(&mut command, input)
}

fn sh(program: &str, args: &[&str]) -> bool {
    ran(Command::new(program).args(args), "").status.success()
}

fn wait_for<T>(what: &str, seconds: u64, mut look: impl FnMut() -> Option<T>) -> T {
    let give_up = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < give_up, "never: {what}");
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Texts the agent as its person, and waits for `answer` to be sent back.
fn text(seen: &Arc<Mutex<Seen>>, home: &Path, guid: &str, answer: &str) {
    let hook = wait_for("a webhook", 60, || {
        seen.lock().unwrap().hooks.last().cloned()
    })
    .1;
    let body = json!({"type": "new-message", "data": {"guid": guid, "isFromMe": false,
        "chatGuid": format!("iMessage;-;{PERSON}"), "handle": {"address": PERSON},
        "text": "Are you there?"}});
    let posted = ureq_post(&hook, &body.to_string());
    println!("webhook answered: {posted}");
    let until = Instant::now() + Duration::from_secs(120);
    while !seen
        .lock()
        .unwrap()
        .sent
        .iter()
        .any(|s| s.contains(answer))
    {
        if Instant::now() > until {
            let now = seen.lock().unwrap();
            println!("sent: {:?}\nodd: {:?}", now.sent, now.odd);
            let log = home.join("AgentBundles/twin.ouro/state/senses/imessage/log");
            println!("{}", std::fs::read_to_string(log).unwrap_or_default());
            v2(&["doctor", "--agent", "twin"], "");
            panic!("no answer `{answer}`");
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    println!("ANSWERED OVER IMESSAGE: {answer}");
}

fn ureq_post(url: &str, body: &str) -> String {
    let out = Command::new("curl")
        .args(["-sS", "-X", "POST", "-H", "content-type: application/json"])
        .args(["--data", body, url])
        .output()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn has_secret() -> bool {
    sh(
        "security",
        &["find-generic-password", "-s", "ouroboros-v2.twin"],
    )
}

#[test]
#[ignore = "takes over a throwaway Mac's launchd and keychain"]
fn a_channel_answers_on_the_next_computer() {
    assert!(
        std::env::var("GITHUB_ACTIONS").is_ok(),
        "only on a throwaway runner"
    );
    let home = PathBuf::from(std::env::var("HOME").unwrap());
    let world = tempfile::tempdir().unwrap();
    let world = world.path();
    let agents = home.join("AgentBundles");
    let cli = home.join(".ouro-cli");
    let bundle = agents.join("twin.ouro");
    assert!(!agents.exists() && !cli.exists());
    let write = |path: PathBuf, text: String| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let git = |args: &[&str]| {
        let at = bundle.to_str().unwrap();
        let who = ["-C", at, "-c", "user.name=t", "-c", "user.email=t@t.test"];
        assert!(sh("git", &[&who[..], args].concat()));
    };

    let (texts, seen) = bluebubbles();
    let says = Arc::new(Mutex::new("Here on the old Mac.".to_string()));
    let brain = model(&says);
    let vault = StandIn::start("twin@example.com", "correct horse");
    vault.put(
        "runtime/copies-key",
        "twin",
        &format!("{}=", "A".repeat(43)),
    );
    let sign_in = json!({"token": "proof-token", "base_url": brain}).to_string();

    println!("== the old Mac ==");
    let remote = world.join("remote.git");
    let remote = remote.to_str().unwrap();
    assert!(sh("git", &["init", "-q", "--bare", "-b", "main", remote]));
    write(
        cli.join("machine.json"),
        json!({"machineId": "machine_old-mac", "hostnameAliases": ["old-mac.local"]}).to_string(),
    );
    let lane = json!({"provider": "github-copilot", "model": "new-model"});
    let agent = json!({"name": "twin", "outward": lane, "inner": lane, "desk": false,
        "sync": {"enabled": true},
        "vault": {"email": "twin@example.com", "serverUrl": vault.url}});
    write(bundle.join("agent.json"), agent.to_string());
    write(
        bundle.join("bundle-meta.json"),
        r#"{"engine": "rust-v2"}"#.into(),
    );
    write(bundle.join(".gitignore"), "state/\n".into());
    write(bundle.join("psyche/SOUL.md"), "Helpful.".into());
    write(
        bundle.join("friends/pat.json"),
        json!({"id": "pat", "name": "Pat", "kind": "human", "trustLevel": "family",
            "externalIds": [{"provider": "imessage", "externalId": PERSON}]})
        .to_string(),
    );
    git(&["init", "-q", "-b", "main"]);
    git(&["remote", "add", "origin", remote]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "agent"]);
    git(&["push", "-q", "-u", "origin", "main"]);
    let keeps = vault.vault(&home, "twin");
    keeps
        .save_copilot_credential("providers/github-copilot", &sign_in)
        .unwrap();
    assert!(v2(&["up", "--agent", "twin"], "").status.success());
    let listen = free();
    let connect = [
        "senses",
        "--connect",
        "imessage",
        "--listen",
        &listen,
        "--server-url",
        &texts,
        "--agent",
        "twin",
    ];
    assert!(v2(&connect, PASSWORD).status.success());
    text(&seen, &home, "in-1", "Here on the old Mac.");
    assert!(has_secret());
    let kept = wait_for("the vault's copy", 300, || keeps.channel("imessage").ok()?);
    let kept: Value = serde_json::from_str(&kept).unwrap();
    println!("the vault keeps it: options {}", kept["options"]);
    v2(&["status", "--agent", "twin"], "");

    println!("== the old Mac is gone ==");
    git(&["add", "-A"]);
    sh(
        "git",
        &["-C", bundle.to_str().unwrap(), "status", "--short"],
    );
    assert!(v2(&["down", "--agent", "twin"], "").status.success());
    let uid = String::from_utf8(Command::new("id").arg("-u").output().unwrap().stdout).unwrap();
    let jobs = home.join("Library/LaunchAgents");
    for entry in std::fs::read_dir(&jobs).unwrap().flatten() {
        let name = entry.file_name().into_string().unwrap();
        let Some(label) = name
            .strip_suffix(".plist")
            .filter(|l| l.starts_with("bot.ouro.v2.twin"))
        else {
            continue;
        };
        sh(
            "launchctl",
            &["bootout", &format!("gui/{}/{label}", uid.trim())],
        );
        std::fs::rename(entry.path(), world.join(&name)).unwrap();
    }
    while sh(
        "security",
        &["delete-generic-password", "-s", "ouroboros-v2.twin"],
    ) {}
    assert!(!has_secret(), "the new Mac's keychain starts empty");
    std::fs::rename(&agents, world.join("old-agents")).unwrap();
    std::fs::rename(&cli, world.join("old-cli")).unwrap();
    *seen.lock().unwrap() = Seen::default();
    *says.lock().unwrap() = "Here on the new Mac.".into();

    println!("== the new Mac ==");
    let clone = ["clone", remote, "--agent", "twin"];
    let shut = v2(&clone, "");
    assert!(String::from_utf8_lossy(&shut.stderr).contains("vault") || !shut.status.success());
    vault.vault(&home, "twin");
    let began = Instant::now();
    let cloned = v2(&clone, "");
    println!("the clone took {:?}", began.elapsed());
    let said = String::from_utf8_lossy(&cloned.stdout).to_string();
    assert!(said.contains("Its channels:"), "{said}");
    text(&seen, &home, "in-2", "Here on the new Mac.");
    assert!(has_secret(), "the new keychain has it now");
    v2(&["senses", "--bring", "--json", "--agent", "twin"], "");
    v2(&["doctor", "--moved", "--agent", "twin"], "");
    assert!(v2(&["down", "--agent", "twin"], "").status.success());
}
