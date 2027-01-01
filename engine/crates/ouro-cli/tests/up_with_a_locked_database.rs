//! `ouro-v2 up` while something else holds the agent's database. Without the database there is no
//! host for the senses, and a daemon without one leaves nobody able to reach the agent.

use crate::patience::{until, until_some};
use ouro_arc::{ArcStore, bundle_db_path};
use ouro_daemon::read_descriptor;
use ouro_sense_sdk::transport::unix_connector;
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, NullSink, OutboundParams, RpcError, SenseClient,
    SenseHandler,
};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

struct Quiet;

impl SenseHandler for Quiet {
    fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        panic!("nothing is sent here")
    }
}

struct Up(Child);

impl Drop for Up {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// An agent whose database `holder` holds.
fn held() -> (tempfile::TempDir, PathBuf, rusqlite::Connection) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("held.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "held", "outward": lane, "inner": lane, "desk": false,
        "senses": {"voice": {"enabled": true}}});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Stay sharp.").unwrap();
    drop(ArcStore::open_bundle(&root).unwrap());
    let holder = rusqlite::Connection::open(bundle_db_path(&root)).unwrap();
    // Outside WAL an exclusive transaction keeps readers out too.
    holder
        .execute_batch("PRAGMA journal_mode = DELETE; BEGIN EXCLUSIVE;")
        .unwrap();
    (dir, root, holder)
}

fn ouro(home: &Path, args: &[&str], root: &Path) -> Command {
    let mut ouro = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
    ouro.args(args)
        .arg("--bundle")
        .arg(root)
        .env("HOME", home)
        .env_remove("OURO_AGENT_HOME")
        .stdin(Stdio::null());
    ouro
}

/// The daemon of `root`, once it has said that it waits for its database.
fn waiting(home: &Path, root: &Path) -> Up {
    let log = home.join("daemon.log");
    let mut daemon = Up(ouro(home, &["up", "--foreground", "--synthetic"], root)
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap());
    until("the daemon says why it has no senses yet", || {
        let said = std::fs::read_to_string(&log).unwrap();
        let ended = daemon.0.try_wait().unwrap();
        assert!(ended.is_none(), "it ended ({ended:?}): {said}");
        said.contains("database is locked")
    });
    assert!(read_descriptor(root).is_none(), "it isn't up yet");
    daemon
}

#[test]
fn a_daemon_that_starts_while_its_database_is_held_waits_for_it_and_then_has_its_senses() {
    let (dir, root, holder) = held();
    let (_, token) = ouro_daemon::ensure_sense_token(&root, "voice").unwrap();
    let socket = ouro_daemon::default_sense_socket_path(&root);
    let _sense = SenseClient::start(
        ClientConfig::new("voice", &token, Capabilities::default()),
        Arc::new(unix_connector(socket.clone())),
        Arc::new(Quiet),
        Arc::new(NullSink),
    );

    let daemon = waiting(dir.path(), &root);
    holder.execute_batch("ROLLBACK").unwrap();

    let record = until_some("the daemon is up", || read_descriptor(&root));
    assert_eq!(record.pid, daemon.0.id(), "the same daemon");
    assert_eq!(
        record.sense_socket.as_deref(),
        Some(&*socket.to_string_lossy())
    );
    let client = ouro_daemon::ControlClient::from_descriptor(&record);
    until("the sense connects by itself", || {
        client.senses().is_ok_and(|now| {
            now["senses"][0]["id"] == "voice" && now["senses"][0]["connected"] == true
        })
    });
}

#[test]
fn a_daemon_told_to_stop_while_it_waits_for_its_database_does_not_come_up_later() {
    let (dir, root, holder) = held();
    let mut daemon = waiting(dir.path(), &root);
    let down = ouro(dir.path(), &["down"], &root).output().unwrap();
    assert!(down.status.success(), "{down:?}");
    let said = String::from_utf8_lossy(&down.stdout);
    assert!(said.contains("stopped while it was starting"), "{said}");
    // Ended, though nobody has collected it yet: that its lock is free isn't enough.
    let found = ouro_sandbox::inspect_process(daemon.0.id()).unwrap();
    assert!(found.is_none_or(|p| p.zombie), "it still runs");
    daemon.0.wait().unwrap();
    drop(holder);
}
