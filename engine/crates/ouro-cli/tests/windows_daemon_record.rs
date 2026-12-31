//! What a Windows daemon's record proves, and what `up` does when it proves nothing.

use ouro_daemon::control_api::Startup;
use ouro_daemon::{ControlClient, DaemonDescriptor, read_descriptor};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("keeper.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::create_dir_all(root.join("state")).unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "keeper", "outward": lane, "inner": lane});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Stay sharp.").unwrap();
    root
}

fn call(root: &Path, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(args)
        .arg("--bundle")
        .arg(root)
        .arg("--json")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{args:?}: {e}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

/// Stops the daemon the bundle's record names, then the one a test's changed record hid.
struct Down(PathBuf, Option<String>);

impl Down {
    fn stop(&self) {
        // One still starting has no record to be stopped by.
        for _ in 0..600 {
            if !Startup::in_progress(&self.0) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["down", "--json", "--bundle"])
            .arg(&self.0)
            .stdin(Stdio::null())
            .output();
    }
}

impl Drop for Down {
    fn drop(&mut self) {
        self.stop();
        if let Some(record) = &self.1 {
            let _ = std::fs::write(DaemonDescriptor::path_for(&self.0), record);
            self.stop();
        }
    }
}

#[derive(Clone)]
struct Program(Arc<Mutex<Child>>);

impl Program {
    fn end(&self) {
        let mut child = self.0.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        self.end();
    }
}

/// An older daemon's record: its process, and nothing to identify it by.
fn older_record(root: &Path, pid: u32, listener: &TcpListener) {
    let record = json!({"pid": pid, "addr": listener.local_addr().unwrap().to_string(),
        "token": "t", "agent": "keeper", "started_at_ms": 1});
    std::fs::write(DaemonDescriptor::path_for(root), record.to_string()).unwrap();
}

#[test]
fn up_asks_nothing_of_a_program_that_took_the_port_while_it_waited() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ping = Command::new("ping")
        .args(["-n", "600", "127.0.0.1"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let old_pid = ping.id();
    let old = Program(Arc::new(Mutex::new(ping)));
    let ending = old.clone();
    older_record(&root, old_pid, &listener);
    let (ended, has_ended) = channel();
    let (asked, was_asked) = channel();
    std::thread::spawn(move || {
        // The old daemon hangs up on the health check, then takes the connection that shows it
        // still runs, so `up` waits and will ask again.
        let (mut health, _) = listener.accept().unwrap();
        let _ = health.read(&mut [0; 4096]);
        drop(health);
        drop(listener.accept().unwrap());
        ending.end();
        // On a slow machine `up` may have asked again before it ended.
        listener.set_nonblocking(true).unwrap();
        while listener.accept().is_ok() {}
        listener.set_nonblocking(false).unwrap();
        ended.send(()).unwrap();
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut request = [0; 4096];
            let read = stream.read(&mut request).unwrap_or(0);
            if read > 0 {
                let _ = asked.send(String::from_utf8_lossy(&request[..read]).into_owned());
            }
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
            );
        }
    });
    let _down = Down(root.clone(), None);
    let up = call(&root, &["up", "--synthetic"]);
    has_ended
        .try_recv()
        .expect("the old daemon ended during the wait");
    assert_eq!(was_asked.try_recv().ok(), None, "{up}");
    assert_eq!(up["data"]["already_running"], false, "{up}");
    assert_ne!(read_descriptor(&root).unwrap().pid, old_pid);
}

#[test]
fn no_command_sends_an_ended_daemons_token_to_its_old_port() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut ended = Command::new("cmd").args(["/C", "exit 0"]).spawn().unwrap();
    ended.wait().unwrap();
    older_record(&root, ended.id(), &listener);
    listener.set_nonblocking(true).unwrap();
    let client = ControlClient::from_descriptor(&read_descriptor(&root).unwrap());
    let why = client.status().unwrap_err();
    assert!(why.contains("has ended"), "{why}");
    assert!(client.post("/v1/usage", &json!({})).is_err());
    assert!(client.stream_turn(&json!({})).is_err());
    assert!(listener.accept().is_err(), "something connected");
}

#[test]
fn up_starts_nothing_beside_a_daemon_whose_record_cannot_place_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let socket = dir.path().join("elsewhere.sock");
    let socket = socket.to_str().unwrap();
    let mut down = Down(root.clone(), None);
    let first = call(&root, &["up", "--synthetic", "--sense-socket", socket]);
    assert_eq!(first["data"]["already_running"], false, "{first}");
    let path = DaemonDescriptor::path_for(&root);
    let record = std::fs::read_to_string(&path).unwrap();
    down.1 = Some(record.clone());
    let mut unplaced: Value = serde_json::from_str(&record).unwrap();
    assert!(unplaced["windows_process"]["bundle_id"].is_string());
    assert_eq!(unplaced["sense_socket"], socket);

    let link = dir.path().join("link.ouro");
    let linked = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([&link, &root])
        .output()
        .unwrap();
    assert!(linked.status.success(), "{linked:?}");
    let status = call(&link, &["status"]);
    assert_eq!(status["data"]["daemon_running"], true, "{status}");

    // The same record in another folder is proven not to be that folder's.
    let copy = bundle(&dir.path().join("copy"));
    std::fs::write(DaemonDescriptor::path_for(&copy), &record).unwrap();
    let status = call(&copy, &["status"]);
    assert_eq!(status["data"]["daemon_running"], false, "{status}");

    // So is one with no folder id whose socket is where another bundle keeps its own.
    unplaced["windows_process"]["bundle_id"] = Value::Null;
    let mut others = unplaced.clone();
    others["sense_socket"] = json!(root.join("state").join("sense.sock"));
    std::fs::write(DaemonDescriptor::path_for(&copy), others.to_string()).unwrap();
    let status = call(&copy, &["status"]);
    assert_eq!(status["data"]["daemon_running"], false, "{status}");
    let own: DaemonDescriptor = serde_json::from_value(others.clone()).unwrap();
    assert!(own.may_contact(&link), "a link to the folder is no other");
    let detour = dir.path().join("copy").join("..").join("keeper.ouro");
    others["sense_socket"] = json!(detour.join("state").join("sense.sock"));
    let own: DaemonDescriptor = serde_json::from_value(others).unwrap();
    assert!(own.may_contact(&root));

    std::fs::write(&path, unplaced.to_string()).unwrap();
    let again = call(&root, &["up", "--synthetic"]);
    assert_eq!(again["data"]["already_running"], true, "{again}");
    assert_eq!(again["data"]["pid"], first["data"]["pid"], "{again}");
    assert_eq!(read_descriptor(&root).unwrap().pid, unplaced["pid"]);
}

/// Builds before `follows_links` recorded the id of the link they were started through, which no
/// other path to the folder matches.
#[test]
fn up_starts_nothing_beside_a_daemon_an_earlier_build_started_through_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let link = dir.path().join("link.ouro");
    let linked = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([&link, &root])
        .output()
        .unwrap();
    assert!(linked.status.success(), "{linked:?}");
    let socket = dir.path().join("elsewhere.sock");
    let socket = socket.to_str().unwrap();
    let mut down = Down(root.clone(), None);
    let first = call(&link, &["up", "--synthetic", "--sense-socket", socket]);
    assert_eq!(first["data"]["already_running"], false, "{first}");
    let path = DaemonDescriptor::path_for(&root);
    let record = std::fs::read_to_string(&path).unwrap();
    down.1 = Some(record.clone());
    let mut earlier: Value = serde_json::from_str(&record).unwrap();
    let process = earlier["windows_process"].as_object_mut().unwrap();
    let link_id = ouro_sandbox::windows_file(&link).unwrap().id_text();
    let real_id = process["bundle_id"].as_str().unwrap().to_owned();
    assert_ne!(real_id, link_id);
    process.insert("bundle_id".into(), json!(link_id));
    process.remove("follows_links");
    std::fs::write(&path, earlier.to_string()).unwrap();

    let again = call(&root, &["up", "--synthetic"]);
    assert_eq!(again["data"]["already_running"], true, "{again}");
    assert_eq!(again["data"]["pid"], first["data"]["pid"], "{again}");
    assert_eq!(read_descriptor(&root).unwrap().pid, earlier["pid"]);

    // Copied to another folder, it still isn't that folder's, whether it has the link's id or
    // the folder's own.
    // The build folder is on another drive than the temporary one on GitHub's machines.
    let elsewhere = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    for copy in [dir.path().join("copy"), elsewhere.path().join("copy")] {
        let copy = bundle(&copy);
        for id in [&link_id, &real_id] {
            earlier["windows_process"]["bundle_id"] = json!(id);
            std::fs::write(DaemonDescriptor::path_for(&copy), earlier.to_string()).unwrap();
            let status = call(&copy, &["status"]);
            let running = &status["data"]["daemon_running"];
            assert_eq!(running, false, "{} {id}: {status}", copy.display());
        }
    }

    // With the link gone nothing shows whose it is, so it may be this folder's.
    std::fs::remove_dir(&link).unwrap();
    let again = call(&root, &["up", "--synthetic"]);
    assert_eq!(again["data"]["pid"], first["data"]["pid"], "{again}");
}
