#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_arc::ArcStore;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use tempfile::TempDir;

pub fn bundle() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".gitignore"), "state/\n").unwrap();
    dir
}

pub fn store_in(dir: &Path) -> ArcStore {
    ArcStore::open_bundle(dir).unwrap()
}

pub fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel.split('/').collect::<std::path::PathBuf>());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

pub fn write_json(root: &Path, rel: &str, v: &Value) {
    write(root, rel, &serde_json::to_string_pretty(v).unwrap());
}

/// Every file under `dir` (recursively), keyed by forward-slash relative path.
pub fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn go(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd {
            let p = e.unwrap().path();
            if p.is_dir() {
                go(base, &p, out);
            } else {
                let rel = p.strip_prefix(base).unwrap();
                let key: Vec<String> = rel
                    .iter()
                    .map(|c| c.to_string_lossy().into_owned())
                    .collect();
                out.insert(key.join("/"), std::fs::read(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    go(dir, dir, &mut out);
    out
}

/// A synthetic v1 bundle: every directory in the RFC table, plus a corrupt-free baseline.
pub fn synthetic_v1(root: &Path) {
    write_json(
        root,
        "bundle-meta.json",
        &json!({"engine": "ts-v1", "custom": {"keep": true}}),
    );
    write_json(
        root,
        "arc/obligations/obl-1.json",
        &json!({"id": "obl-1", "status": "pending", "title": "Reply to synthetic friend"}),
    );
    write_json(
        root,
        "arc/obligations/obl-2.json",
        &json!({"id": "obl-2", "status": "fulfilled", "title": "Done thing"}),
    );
    write_json(
        root,
        "arc/obligations/inner/obl-i1.json",
        &json!({"id": "obl-i1", "status": "pending", "title": "Inner return"}),
    );
    write_json(
        root,
        "arc/cares/care-1.json",
        &json!({"id": "care-1", "title": "Synthetic care", "status": "active"}),
    );
    write_json(
        root,
        "arc/intentions/int-1.json",
        &json!({"id": "int-1", "title": "Synthetic intention"}),
    );
    write_json(
        root,
        "arc/episodes/ep-1.json",
        &json!({"id": "ep-1", "summary": "an episode"}),
    );
    write_json(
        root,
        "arc/packets/pkt-1.json",
        &json!({"id": "pkt-1", "files": ["a", "b"]}),
    );
    write_json(
        root,
        "arc/evolution/cases/case-1.json",
        &json!({"id": "case-1", "goal": "improve"}),
    );
    write(
        root,
        "arc/evolution/traces/case-1.jsonl",
        "{\"step\":1}\n{\"step\":2}\n{\"step\":3}\n",
    );
    write(
        root,
        "arc/flight-recorder/events/2026-01-02.jsonl",
        "{\"e\":\"a\"}\n{\"e\":\"b\"}\n",
    );
    write_json(
        root,
        "arc/flight-recorder/habit-receipts/run-1.json",
        &json!({"run": "run-1", "ok": true}),
    );
    write_json(
        root,
        "arc/flight-recorder/context-loss-sentinel/s-1.json",
        &json!({"id": "s-1"}),
    );
    write_json(
        root,
        "arc/flight-recorder/latest.json",
        &json!({"latest": "2026-01-02"}),
    );
    write_json(root, "arc/claims/c-1.json", &json!({"id": "c-1"}));
    write_json(root, "arc/awaiting/habits/h-1.json", &json!({"id": "h-1"}));
    write_json(root, "arc/history/hist-1.json", &json!({"id": "hist-1"}));
    write_json(root, "arc/friends/state/f-1.json", &json!({"id": "f-1"}));
    write_json(root, "arc/tasks/t-1.json", &json!({"id": "t-1"}));
    write_json(root, "arc/mystery/m-1.json", &json!({"id": "m-1"}));
    write_json(root, "state/presence/self.json", &json!({"status": "here"}));
}
