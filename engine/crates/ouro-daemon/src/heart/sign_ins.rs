//! Keeps the sign-ins `vault.keychain` in `agent.json` lists through a login keychain that macOS
//! replaced ([`ouro_vault::KeptSignIns`]).

use crate::Daemon;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_vault::{AgentVault, KeptSignIns, SignIn};
use std::collections::BTreeSet;
use std::sync::{Arc, Weak};
use std::time::Duration;

/// How often to see whether the keychain changed, which is one `security` call (lane
/// keychain-refill, 2026-12-24, a guess): a token changed later than this before a restart that
/// replaces the keychain is lost.
const LOOK: Duration = Duration::from_secs(60);

/// Looks on a thread of its own for as long as `daemon` lives, first at once.
pub fn keep(daemon: &Arc<Daemon>) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let daemon = Arc::downgrade(daemon);
    let _ = std::thread::Builder::new()
        .name("ouro-sign-ins".into())
        .spawn(move || watch(&daemon));
}

fn watch(daemon: &Weak<Daemon>) {
    let mut kept = KeptSignIns::default();
    let mut told = BTreeSet::new();
    loop {
        let Some(bundle) = daemon.upgrade().map(|d| d.bundle().root().to_path_buf()) else {
            return;
        };
        let listed = SignIn::listed(&bundle);
        let looked = match (AgentVault::of(&bundle), listed.is_empty()) {
            (Some(vault), false) => ouro_core::turn::local_machine_id()
                .map_err(|e| e.to_string())
                .and_then(|m| kept.look(&vault, &m, &listed).map_err(|e| e.to_string())),
            _ => Ok(ouro_vault::Looked::default()),
        };
        let Some(daemon) = daemon.upgrade() else {
            return;
        };
        let say = |event, level, name, text: String| {
            let now = daemon.clock().now_ms();
            let event = TelemetryEvent::new("daemon", event, level, now).attr(name, text);
            daemon.telemetry_sink().emit(event);
        };
        let (put_back, problems) = match looked {
            Ok(looked) => (looked.put_back, looked.problems),
            Err(why) => (Vec::new(), vec![why]),
        };
        if !put_back.is_empty() {
            let services = put_back.join(", ");
            say("sign_ins_put_back", Level::Info, "services", services);
        }
        // Each problem once, until it is gone.
        let problems: BTreeSet<String> = problems.into_iter().collect();
        for why in problems.difference(&told) {
            say("sign_ins_not_kept", Level::Warn, "error", why.clone());
        }
        told = problems;
        drop(daemon);
        std::thread::sleep(LOOK);
    }
}
