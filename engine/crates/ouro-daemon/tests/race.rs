#[path = "../../../probe_race.rs"]
mod probe;
use ouro_daemon::{ControlConfig, ControlServer, Daemon, SyntheticModel};
use std::sync::Arc;
use std::time::Duration;

#[test]
#[ignore = "race"]
fn race() {
    let up: Vec<_> = (0..4).map(|_| {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("companion.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(root.join("agent.json"), r#"{"name":"companion","outward":{"provider":"synthetic","model":"synthetic-1"},"inner":{"provider":"synthetic","model":"synthetic-1"},"senses":{"cli":{"enabled":true}}}"#).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let server = ControlServer::start(daemon, Arc::new(SyntheticModel), None, ControlConfig { bind_addr: "127.0.0.1:0".into(), write_descriptor: false, ..ControlConfig::default() }).unwrap();
        (server, dir)
    }).collect();
    let at: Vec<_> = up.iter().map(|(s, _)| (s.local_addr(), s.bearer_token().to_string())).collect();
    probe::pings("daemon", &at, "/v1/events", Duration::from_millis(500));
}
