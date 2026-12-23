//! `ouro-v2 doctor` on a daemon that has lost its lock on its own database: doctor says so, and
//! doesn't open the database, which would truncate or delete files the daemon still uses.

use ouro_arc::{ArcStore, bundle_db_path};
use ouro_core::exec::*;
use ouro_daemon::{ControlConfig, ControlServer, Daemon};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Lines, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;

/// What a child process prints when it has done what it was told, and waits.
const READY: &str = "child ready";

/// Four bytes of `-shm` that SQLite never writes (`WalCkptInfo.notUsed0` in sqlite3.c), so what a
/// test puts there is gone only once the file has been truncated.
const UNUSED: u64 = 132;

struct Unasked;

impl ModelExecutor for Unasked {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        panic!("doctor asked the model")
    }
}

/// A process with the bundle's database open: the daemon, or another user of it (`mcp-serve`).
struct Holder {
    child: Child,
    stdin: ChildStdin,
    said: Lines<BufReader<ChildStdout>>,
}

impl Holder {
    fn start(role: &str, root: &Path) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "doctor_database_lock::the_holder"])
            .args(["--nocapture", "--test-threads=1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let said = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut holder = Self { child, stdin, said };
        holder.tell(&format!("{role} {}", root.display()));
        holder
    }

    fn tell(&mut self, what: &str) {
        writeln!(self.stdin, "{what}").unwrap();
        assert!(self.said.any(|line| line.unwrap().contains(READY)));
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Plays [`Holder`]: told `daemon <bundle>` or `other <bundle>` on stdin, then, to lose its lock,
/// `drop`. Told nothing, it ends at once.
#[test]
#[ignore = "child-process helper; run by the test below"]
fn the_holder() {
    let mut stdin = std::io::stdin().lines().map_while(Result::ok);
    let Some(told) = stdin.next() else { return };
    let Some((role, root)) = told.split_once(' ') else {
        return;
    };
    let store = ArcStore::open_bundle(Path::new(root)).unwrap();
    store.put_record("cares", role, &json!({})).unwrap();
    let _server = (role == "daemon").then(|| {
        let daemon = Arc::new(Daemon::open(root).unwrap());
        ControlServer::start(daemon, Arc::new(Unasked), None, ControlConfig::default()).unwrap()
    });
    println!("{READY}");
    while stdin.next().is_some() {
        drop(std::fs::File::open(shm(Path::new(root))).unwrap());
        println!("{READY}");
    }
}

fn shm(root: &Path) -> PathBuf {
    bundle_db_path(root).with_extension("db-shm")
}

fn doctor(root: &Path, home: &Path, more: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["doctor", "--json", "--bundle"])
        .arg(root)
        .args(more)
        .env("HOME", home)
        .output()
        .unwrap();
    let text = if out.stdout.is_empty() {
        out.stderr
    } else {
        out.stdout
    };
    serde_json::from_slice(&text).unwrap()
}

fn database_line(report: &Value) -> &Value {
    let lines = report["data"]["lines"].as_array();
    let mut lines = lines.unwrap_or_else(|| panic!("{report}")).iter();
    lines
        .find(|l| l["area"] == "database")
        .unwrap_or_else(|| panic!("no `database` line in {report}"))
}

#[test]
fn doctor_reports_a_lost_lock_and_leaves_the_database_alone() {
    for others in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lock.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "I keep promises.").unwrap();
        let lane = json!({"provider": "synthetic", "model": "m1"});
        let agent = json!({"name": "lock", "outward": lane, "inner": lane, "senses": {"imessage": {"enabled": true}}});
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();

        let mut daemon = Holder::start("daemon", &root);
        let _other = others.then(|| Holder::start("other", &root));
        let pid = daemon.child.id().to_string();
        let healthy = doctor(&root, dir.path(), &[]);
        let line = database_line(&healthy);
        assert!(
            line["ok"] == true && line["says"].as_str().unwrap().contains(&pid),
            "{line}"
        );

        daemon.tell("drop");
        let mut file = std::fs::File::options()
            .write(true)
            .open(shm(&root))
            .unwrap();
        file.seek(SeekFrom::Start(UNUSED)).unwrap();
        file.write_all(b"kept").unwrap();
        for more in [&[][..], &["--probe", "--fix"][..]] {
            let report = doctor(&root, dir.path(), more);
            let after = std::fs::read(shm(&root)).unwrap();
            assert!(
                after
                    .get(UNUSED as usize..)
                    .is_some_and(|b| b.starts_with(b"kept")),
                "doctor truncated `-shm`: {report}"
            );
            let found = report["data"]["diagnostics"].as_array().unwrap();
            let lost = found.iter().find(|d| d["code"] == "database_lock_lost");
            let lost = lost.unwrap_or_else(|| panic!("the lost lock is not in {report}"));
            assert!(lost["message"].as_str().unwrap().contains(&pid), "{lost}");
            let fix = lost["repair"].as_str().unwrap();
            assert!(fix.contains("ouro-v2 restart --bundle"), "{lost}");
            assert_eq!(report["data"]["ok"], false, "{report}");
            if more.is_empty() {
                let line = database_line(&report);
                assert!(line["ok"] == false && line["fix"] == fix, "{line}");
                assert_eq!(report["data"]["lines"].as_array().unwrap().len(), 1);
            }
        }
    }
}
