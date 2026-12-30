//! Proof for ourostack/ouroboros#4282, run once on a throwaway hosted Mac: the published programs,
//! real launchd and login keychain, with stand-ins for the vault and the model.

use ouro_vault::stand_in::StandIn;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Passes bytes on, or holds what a client sends while `stalls` is set.
fn slow_door(to: String, stalls: Arc<AtomicBool>, held: Arc<AtomicUsize>) -> String {
    let door = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", door.local_addr().unwrap());
    let to = to.trim_start_matches("http://").to_string();
    std::thread::spawn(move || {
        for client in door.incoming().flatten() {
            let Ok(server) = TcpStream::connect(&to) else {
                continue;
            };
            let (mut back_in, mut back_out) =
                (server.try_clone().unwrap(), client.try_clone().unwrap());
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut back_in, &mut back_out);
                let _ = back_out.shutdown(std::net::Shutdown::Both);
            });
            let (stalls, held) = (stalls.clone(), held.clone());
            std::thread::spawn(move || {
                let (mut client, mut server) = (client, server);
                let mut some = [0; 4096];
                while let Ok(n @ 1..) = client.read(&mut some) {
                    if stalls.load(Ordering::SeqCst) {
                        held.fetch_add(1, Ordering::SeqCst);
                        while stalls.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                    if server.write_all(&some[..n]).is_err() {
                        break;
                    }
                }
                let _ = server.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    url
}

/// A model that refuses every sign-in but `good`.
fn model(good: &Arc<Mutex<String>>, refused: &Arc<AtomicUsize>) -> String {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.server_addr().to_ip().unwrap());
    let (good, refused) = (good.clone(), refused.clone());
    std::thread::spawn(move || {
        for mut request in server.incoming_requests() {
            let mut body = String::new();
            let _ = request.as_reader().read_to_string(&mut body);
            let says = good.lock().unwrap().clone();
            let let_in = request
                .headers()
                .iter()
                .any(|h| h.field.equiv("authorization") && h.value.as_str().contains(&says));
            if !let_in {
                refused.fetch_add(1, Ordering::SeqCst);
                let no = tiny_http::Response::from_string("unauthorized: token expired");
                let _ = request.respond(no.with_status_code(401));
                continue;
            }
            let answer = if request.url().ends_with("/models") {
                json!({"data": [{"id": "new-model", "supported_endpoints": ["/chat/completions"]}]})
                    .to_string()
            } else {
                let said = json!({"choices": [{"delta": {"content": "Here now."}, "finish_reason": "stop"}]});
                format!("data: {said}\n\ndata: [DONE]\n\n")
            };
            let kind = tiny_http::Header::from_bytes("content-type", "text/event-stream").unwrap();
            let _ = request.respond(tiny_http::Response::from_string(answer).with_header(kind));
        }
    });
    url
}

fn ran(command: &mut Command) -> Output {
    let shown = format!("{command:?}");
    let out = command.output().unwrap();
    println!(
        "$ {shown}\n[{:?}] {}{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn v2(program: &Path, words: &[&str]) -> Output {
    ran(Command::new(program)
        .args(words)
        .env("OURO_VAULT_UNLOCK_STORE", "plaintext-file"))
}

fn wait_for(what: &str, seconds: u64, mut look: impl FnMut() -> bool) {
    let give_up = Instant::now() + Duration::from_secs(seconds);
    while !look() {
        assert!(Instant::now() < give_up, "never: {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn published(version: &str, into: &Path) -> PathBuf {
    let name = format!("ouro-v2-{version}-aarch64-apple-darwin");
    let from =
        format!("https://github.com/ourostack/ouroboros/releases/download/{version}/{name}.tar.gz");
    let at = into.join(version);
    std::fs::create_dir_all(&at).unwrap();
    let packed = at.join("packed.tar.gz");
    assert!(
        ran(Command::new("curl")
            .args(["-fsSL", "-o"])
            .arg(&packed)
            .arg(&from))
        .status
        .success()
    );
    assert!(
        ran(Command::new("tar")
            .arg("-xzf")
            .arg(&packed)
            .arg("-C")
            .arg(&at))
        .status
        .success()
    );
    let found = ran(Command::new("find")
        .arg(&at)
        .args(["-name", "ouro-v2", "-type", "f"]));
    PathBuf::from(
        String::from_utf8(found.stdout)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
}

/// How long the waiting turn takes to answer after its sign-in is repaired in the keychain, while
/// the vault is stalled for longer than anything here waits.
fn answers_after(program: &Path, name: &str, home: &Path) -> Duration {
    let (stalls, held) = (Arc::new(AtomicBool::new(false)), Arc::default());
    let refused = Arc::default();
    let good = Arc::new(Mutex::new("old-token".to_string()));
    let brain = model(&good, &refused);
    let mut vault = StandIn::start(&format!("{name}@example.com"), "correct horse");
    vault.url = slow_door(vault.url.clone(), stalls.clone(), Arc::clone(&held));
    vault.put("runtime/copies-key", name, &format!("{}=", "A".repeat(43)));
    let sign_in = |token: &str| json!({"token": token, "base_url": brain}).to_string();
    let bundle = home.join(format!("AgentBundles/{name}.ouro"));
    std::fs::create_dir_all(bundle.join("psyche")).unwrap();
    let lane = json!({"provider": "github-copilot", "model": "new-model"});
    let agent = json!({"name": name, "outward": lane, "inner": lane, "desk": false,
        "autoUpdate": false,
        "vault": {"email": format!("{name}@example.com"), "serverUrl": vault.url}});
    std::fs::write(bundle.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(bundle.join("bundle-meta.json"), r#"{"engine": "rust-v2"}"#).unwrap();
    std::fs::write(bundle.join("psyche/SOUL.md"), "Helpful.").unwrap();
    vault
        .vault(home, name)
        .save_copilot_credential("providers/github-copilot", &sign_in("old-token"))
        .unwrap();
    v2(program, &["up", "--agent", name]);
    let say = |words: &str| {
        let said = [
            "run-turn",
            "--agent",
            name,
            "--session",
            "desk",
            "--message",
            words,
            "--json",
        ];
        v2(program, &said)
    };
    let first = say("Are you there?");
    assert!(String::from_utf8_lossy(&first.stdout).contains("Here now."));
    let service = format!("ouroboros-v2.{name}");
    let item = ["-s", &service, "-a", "providers/github-copilot"];
    let kept = ran(Command::new("security")
        .arg("find-generic-password")
        .args(item));
    println!("kept in the keychain before: {}", kept.status.success());
    let status = v2(program, &["status", "--agent", name, "--json"]);
    let status: Value = serde_json::from_slice(&status.stdout).unwrap_or_default();
    println!("RUNS: {}", status["data"]);

    *good.lock().unwrap() = "new-token".into();
    let before = refused.load(Ordering::SeqCst);
    let took = std::thread::scope(|s| {
        let turn = s.spawn(|| say("And now?"));
        wait_for("the sign-in is refused", 60, || {
            refused.load(Ordering::SeqCst) > before
        });
        // From here on the vault says nothing, as one that is slow does.
        held.store(0, Ordering::SeqCst);
        stalls.store(true, Ordering::SeqCst);
        wait_for("the waiting turn asks the vault", 180, || {
            held.load(Ordering::SeqCst) > 0
        });
        println!("the vault was asked and stalls; now the keychain is repaired");
        let new = sign_in("new-token");
        let repair = Command::new("security")
            .args(["add-generic-password", "-U"])
            .args(item)
            .args(["-w", &new])
            .status()
            .unwrap();
        assert!(repair.success());
        let began = Instant::now();
        while !turn.is_finished() && began.elapsed() < Duration::from_secs(300) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let took = began.elapsed();
        let still = stalls.swap(false, Ordering::SeqCst);
        assert!(still);
        let said = turn.join().unwrap();
        println!(
            "answered: {}",
            String::from_utf8_lossy(&said.stdout).contains("Here now.")
        );
        took
    });
    v2(program, &["down", "--agent", name]);
    println!(
        "RESULT {name}: answered {took:?} after the repair; the vault was asked {} times meanwhile",
        held.load(Ordering::SeqCst)
    );
    took
}

#[test]
#[ignore = "takes over a throwaway Mac's launchd and keychain"]
fn a_repaired_sign_in_is_used_while_the_vault_is_slow() {
    assert!(
        std::env::var("GITHUB_ACTIONS").is_ok(),
        "only on a throwaway runner"
    );
    let home = PathBuf::from(std::env::var("HOME").unwrap());
    assert!(!home.join("AgentBundles").exists());
    let world = tempfile::tempdir().unwrap();
    let old = published("v2-2.0.47", world.path());
    let new = published("v2-2.0.48", world.path());
    let new_took = answers_after(&new, "after", &home);
    let old_took = answers_after(&old, "before", &home);
    println!("RESULT v2-2.0.47 {old_took:?}, v2-2.0.48 {new_took:?}");
    assert!(new_took < Duration::from_secs(20));
}
