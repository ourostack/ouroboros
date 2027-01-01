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
    for (soft, hard, expected) in [
        (256, Some(512), 512),
        (256, Some(256), 256),
        (256, Some(20_000), 10_240),
        (20_000, Some(20_000), 20_000),
        (256, None, 10_240),
    ] {
        daemon_limits(soft, hard, expected);
    }
}

#[test]
fn a_finite_inherited_hard_limit_is_respected() {
    let home = tempfile::tempdir().unwrap();
    let output = isolated("python3", home.path())
        .args([
            "-c",
            "import os,resource,sys; hard=resource.getrlimit(resource.RLIMIT_NOFILE)[1]; hard=4096 if hard==resource.RLIM_INFINITY else min(4096,hard); resource.setrlimit(resource.RLIMIT_NOFILE,(min(256,hard),hard)); os.execv(sys.argv[1],sys.argv[1:])",
        ])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "process_files::a_daemon_started_with_256_files_reports_its_own_raised_limit",
            "--nocapture",
            "--test-threads=1",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    println!("{}", String::from_utf8_lossy(&output.stdout));
}

fn daemon_limits(soft: u64, hard: Option<u64>, expected: u64) {
    let home = tempfile::tempdir().unwrap();
    let inherited = isolated("python3", home.path())
        .args([
            "-c",
            "import json,resource; hard=resource.getrlimit(resource.RLIMIT_NOFILE)[1]; print(json.dumps(None if hard==resource.RLIM_INFINITY else hard))",
        ])
        .output()
        .unwrap();
    assert!(inherited.status.success(), "{inherited:?}");
    let inherited: Value = serde_json::from_slice(&inherited.stdout).unwrap();
    let hard = hard.map(|hard| inherited.as_u64().map_or(hard, |maximum| hard.min(maximum)));
    let hard_value = hard.map_or(inherited, |hard| json!(hard));
    let soft = hard_value.as_u64().map_or(soft, |hard| soft.min(hard));
    let expected = hard_value
        .as_u64()
        .map_or(expected, |hard| expected.min(hard));
    let hard = hard.map_or_else(
        || "resource.getrlimit(resource.RLIMIT_NOFILE)[1]".to_string(),
        |hard| hard.to_string(),
    );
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
                &format!("import os,resource,sys; resource.setrlimit(resource.RLIMIT_NOFILE,({soft},{hard})); os.execv(sys.argv[1],sys.argv[1:])"),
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
    // On a busy Mac a daemon that has just started can take over 2 seconds for its first full status.
    let status = client
        .clone()
        .with_read_timeout(ControlClient::DEFAULT_READ_TIMEOUT)
        .status()
        .unwrap();
    let files = &status["process_files"];
    assert_eq!(files["pid"], daemon.0.id(), "{status}");
    assert_eq!(files["soft_limit"], expected, "{status}");
    assert_eq!(files["hard_limit"], hard_value, "{status}");
    assert!(
        files["open"]
            .as_u64()
            .is_some_and(|n| n > 3 && n < expected),
        "{status}"
    );

    // A fresh CLI reader has a deliberately different limit from the daemon.
    let deadline = Instant::now() + Duration::from_secs(60);
    let answer = loop {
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
        // `status` gave up before the daemon answered.
        if answer["data"]["daemon_silent"].is_null() || Instant::now() > deadline {
            break answer;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(
        answer["data"]["process_files"]["pid"],
        daemon.0.id(),
        "{answer}"
    );
    assert_eq!(
        answer["data"]["process_files"]["soft_limit"], expected,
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

#[test]
fn bounded_exhaustion_recovers_and_a_select_child_gets_low_descriptors() {
    let home = tempfile::tempdir().unwrap();
    let output = isolated("python3", home.path())
        .args([
            "-c",
            "import os,resource,sys; resource.setrlimit(resource.RLIMIT_NOFILE,(256,1536)); os.execv(sys.argv[1],sys.argv[1:])",
        ])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "process_files::the_bounded_pressure_fixture",
            "--nocapture",
            "--test-threads=1",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    println!("{}", String::from_utf8_lossy(&output.stdout));
}

#[test]
#[ignore = "bounded child-process helper, started with its own limits"]
fn the_bounded_pressure_fixture() {
    use ouro_daemon::heart::git::run_until;
    use ouro_daemon::process_files::{raise_soft_limit, snapshot};
    use std::sync::atomic::AtomicBool;

    raise_soft_limit().unwrap();
    let mut held = Vec::new();
    for _ in 0..1100 {
        held.push(std::fs::File::open("/dev/null").unwrap());
    }
    let measured = snapshot().unwrap();
    assert!(measured["open"].as_u64().unwrap() >= 1100, "{measured}");
    println!("busy fixture: {measured}");
    let child = || {
        let mut child = Command::new("python3");
        child.args(["-c", "import os,resource,select,json; fd=os.open(os.devnull,os.O_RDONLY); assert fd<1024; select.select([fd],[],[],0); print(json.dumps({'child_fd':fd,'limits':resource.getrlimit(resource.RLIMIT_NOFILE)}))"]);
        child
    };
    let run = |command| {
        run_until(
            command,
            None,
            Duration::from_secs(10),
            &AtomicBool::new(false),
        )
    };
    // The actual reference runner's temporary files and pipes are not inherited at high numbers.
    let working = run(child()).unwrap();
    assert!(working.contains("\"child_fd\": 3"), "{working}");
    println!("select child under pressure: {working}");
    let exhaustion = loop {
        assert!(held.len() < 1536, "fixture exceeded its own hard limit");
        match std::fs::File::open("/dev/null") {
            Ok(file) => held.push(file),
            Err(error) => break error,
        }
    };
    assert_eq!(exhaustion.raw_os_error(), Some(24));
    let failed = run(child()).unwrap_err();
    assert!(failed.contains("(os error 24)"), "{failed}");
    let unavailable = snapshot().unwrap();
    assert!(unavailable["open"].is_null(), "{unavailable}");
    assert!(
        unavailable["error"]
            .as_str()
            .unwrap()
            .contains("(os error 24)"),
        "{unavailable}"
    );
    assert_eq!(unavailable["soft_limit"], 1536);
    println!("transient reference read: {failed}; count: {unavailable}");
    drop(held);
    assert!(run(child()).unwrap().contains("\"child_fd\": 3"));
}
