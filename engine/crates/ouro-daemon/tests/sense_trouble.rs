//! A sense in trouble reaches the agent's next turn: a plugin that tells the host it is in
//! `error` (such as sense-a2a when other agents can't reach it), or that has dropped its link, is
//! named in the turn's evidence with a nudge to fix it now, and leaves it once it recovers.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_core::{CancelToken, ModelError, ModelExecutor, ModelRequest, ModelStream};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_mind::prompt::turn_context_of;
use ouro_sense_host::host::Host;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, HealthStatus, NullSink, OutboundParams, RpcError,
    SenseClient, SenseHandler,
};
use serde_json::json;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(20);

fn write_file(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

struct Quiet;

impl SenseHandler for Quiet {
    fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Ok(DeliveryReceipt {
            external_message_id: "x".into(),
            delivered_at: 1,
        })
    }
}

#[derive(Default)]
struct Capturing {
    seen: Mutex<Vec<ModelRequest>>,
}

impl ModelExecutor for Capturing {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        self.seen.lock().unwrap().push(r.clone());
        SyntheticModel.complete(r, c)
    }
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The `<turn_context>` of a fresh turn run now.
fn next_turn_context(daemon: &Daemon, model: &Capturing, n: usize) -> String {
    let req = TurnRequest::new(&format!("s{n}"), "hi");
    daemon.run_turn(&req, model).unwrap();
    let seen = model.seen.lock().unwrap();
    let last = seen.last().unwrap();
    let msg = last
        .messages
        .iter()
        .rev()
        .find(|m| turn_context_of(m).is_some())
        .unwrap();
    turn_context_of(msg).unwrap().to_string()
}

#[test]
fn a_sense_in_trouble_is_named_in_the_next_turn_until_it_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("agent.ouro");
    write_file(&root, ".gitignore", "state/\n");
    write_file(
        &root,
        "agent.json",
        &json!({
            "name": "agent",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}, "a2a": {"enabled": true}, "teams": {"enabled": false}},
        })
        .to_string(),
    );
    write_file(&root, "psyche/SOUL.md", "Helpful.");
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let model = Capturing::default();

    // No sense host: nothing to say.
    assert!(!next_turn_context(&daemon, &model, 0).contains("sense_trouble"));

    let host: Host = build_sense_host(
        Arc::clone(&daemon),
        Arc::new(SyntheticModel),
        LaneName::Outward,
        vec![],
    )
    .unwrap();
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(&root, "a2a").unwrap();
    let connector = {
        let host = host.clone();
        move || -> std::io::Result<Connection> {
            let (plugin_end, host_end) = duplex();
            let host = host.clone();
            std::thread::spawn(move || host.serve_connection(host_end));
            Ok(plugin_end)
        }
    };
    let mut cfg = ClientConfig::new("a2a", &token, Capabilities::default());
    cfg.heartbeat_override = Some(Duration::from_millis(20));
    let plugin = SenseClient::start(
        cfg,
        Arc::new(connector),
        Arc::new(Quiet),
        Arc::new(NullSink),
    );
    assert!(plugin.wait_connected(WAIT));
    let status = |s: &str| {
        let host = host.clone();
        let s = s.to_string();
        move || {
            host.health("a2a")
                .and_then(|h| serde_json::to_value(h.status).ok())
                .is_some_and(|v| v == s.as_str())
        }
    };

    plugin.set_health(HealthStatus::Running, None);
    wait_until("running", status("running"));
    assert!(!next_turn_context(&daemon, &model, 1).contains("sense_trouble"));

    plugin.set_health(
        HealthStatus::Error,
        Some("2 sends to other agents failed in a row,\nso they aren't hearing from you"),
    );
    wait_until("error", status("error"));
    let ctx = next_turn_context(&daemon, &model, 2);
    assert!(
        ctx.contains(
            "sense_trouble: a2a (error: 2 sends to other agents failed in a row, so they aren't \
             hearing from you). This is broken now: unless it's low-grade drag, start its fix \
             this turn (a coding agent or a lane), shipping it yourself if you can push to its \
             repo and sending it upstream if you can't."
        ),
        "{ctx}"
    );

    plugin.set_health(HealthStatus::NeedsConfig, None);
    wait_until("needs_config", status("needs_config"));
    assert!(
        next_turn_context(&daemon, &model, 3).contains("sense_trouble: a2a (needs_config)."),
        "a status with no detail is named alone"
    );

    plugin.set_health(HealthStatus::Running, None);
    wait_until("recovered", status("running"));
    assert!(!next_turn_context(&daemon, &model, 4).contains("sense_trouble"));

    // A sense that reported in and then dropped its link is in trouble too.
    plugin.shutdown();
    wait_until("disconnect", || !host.is_connected("a2a"));
    let ctx = next_turn_context(&daemon, &model, 5);
    assert!(ctx.contains("sense_trouble: a2a (disconnected)."), "{ctx}");
}
