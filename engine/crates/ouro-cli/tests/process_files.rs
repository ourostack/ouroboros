//! Child-only limits on disposable synthetic daemons, through the real CLI.

use ouro_daemon::{ControlClient, read_descriptor};
use serde_json::{Value, json};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn isolated(program: &str, home: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", home)
        .env("TMPDIR", home)
        .current_dir(home)
        .stdin(Stdio::null());
    command
}

#[test]
fn a_daemon_started_with_256_files_reports_its_own_raised_limit() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("files.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Keep the fixture steady.").unwrap();
    std::fs::write(
        root.join("agent.json"),
        json!({
            "name": "files",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}},
            "autoUpdate": false,
        })
        .to_string(),
    )
    .unwrap();
    let log = std::fs::File::create(home.path().join("daemon.log")).unwrap();
    let exe = env!("CARGO_BIN_EXE_ouro-v2");
    // Python changes only its own limits, then replaces itself with the real daemon.
    let mut daemon = Running(
        isolated("python3", home.path())
            .args([
                "-c",
                "import os,resource,sys; resource.setrlimit(resource.RLIMIT_NOFILE,(256,512)); os.execv(sys.argv[1],sys.argv[1:])",
                exe,
                "up",
                "--foreground",
                "--bundle",
            ])
            .arg(&root)
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let (descriptor, client) = loop {
        assert!(
            daemon.0.try_wait().unwrap().is_none(),
            "daemon exited: {}",
            std::fs::read_to_string(home.path().join("daemon.log")).unwrap()
        );
        if let Some(descriptor) = read_descriptor(&root) {
            let client = ControlClient::from_descriptor(&descriptor)
                .with_read_timeout(Duration::from_secs(2));
            if client.health().is_ok() {
                break (descriptor, client);
            }
        }
        assert!(Instant::now() < deadline, "daemon did not start");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(descriptor.pid, daemon.0.id());
    let status = client.status().unwrap();
    let files = &status["process_files"];
    assert_eq!(files["pid"], daemon.0.id(), "{status}");
    assert_eq!(files["soft_limit"], 512, "{status}");
    assert_eq!(files["hard_limit"], 512, "{status}");
    assert!(
        files["open"].as_u64().is_some_and(|n| n > 3 && n < 512),
        "{status}"
    );

    // A fresh CLI reader has a deliberately different limit from the daemon.
    let output = isolated("python3", home.path())
        .args([
            "-c",
            "import os,resource,sys; resource.setrlimit(resource.RLIMIT_NOFILE,(128,128)); os.execv(sys.argv[1],sys.argv[1:])",
            exe,
            "status",
            "--json",
            "--bundle",
        ])
        .arg(&root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        answer["data"]["process_files"]["pid"],
        daemon.0.id(),
        "{answer}"
    );
    assert_eq!(
        answer["data"]["process_files"]["soft_limit"], 512,
        "{answer}"
    );
    println!(
        "live daemon and fresh CLI: {}",
        answer["data"]["process_files"]
    );
    client.shutdown().unwrap();
    assert!(daemon.0.wait().unwrap().success());
    let offline = isolated(exe, home.path())
        .args(["status", "--json", "--bundle"])
        .arg(&root)
        .output()
        .unwrap();
    let offline: Value = serde_json::from_slice(&offline.stdout).unwrap();
    assert!(offline["data"]["process_files"].is_null(), "{offline}");
}
