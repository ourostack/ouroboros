#![allow(dead_code)]

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub fn write(root: &Path, rel: &str, content: &str) {
    let path = rel.split('/').fold(root.to_path_buf(), |p, c| p.join(c));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

pub fn agent_json() -> Value {
    json!({
        "name": "testagent",
        "phrases": {"thinking": ["hmm"], "tool": ["on it"], "followup": ["still here"]},
        "humanFacing": {"provider": "anthropic", "model": "model-a"},
        "agentFacing": {"provider": "openai-codex", "model": "model-b"},
        "senses": {"cli": {"enabled": true}, "teams": {"enabled": false}, "mail": {"enabled": true}},
        "vault": {"email": "testagent@example.invalid", "serverUrl": "https://vault.example.invalid"},
        "context": {"soft_compaction_ratio": 0.7, "hard": 0.9, "compaction_reserve_tokens": 9000},
        "desks": {"main": {"path": "desk"}},
        "providerFallback": {"enabled": true}
    })
}

/// A synthetic v1 bundle with every directory the loader knows.
pub fn v1_bundle(root: &Path, agent: &Value) {
    write(
        root,
        "agent.json",
        &serde_json::to_string_pretty(agent).unwrap(),
    );
    write(
        root,
        "bundle-meta.json",
        r#"{"engine":"v1","schemaRevision":3}"#,
    );
    write(root, "psyche/SOUL.md", "soul text\nline two\n");
    write(root, "psyche/IDENTITY.md", "identity text");
    write(root, "psyche/LORE.md", "lore text");
    write(root, "psyche/ASPIRATIONS.md", "aspirations text");
    write(
        root,
        "friends/friend-1.json",
        r#"{"id":"friend-1","trust":"family"}"#,
    );
    write(
        root,
        "habits/morning.md",
        "---\ntitle: \"Morning check\"\ncadence: daily\nlastRun: 2026-01-01T08:00:00Z\nstatus: active\n---\nLook at the inbox.\n",
    );
    write(root, "skills/triage/SKILL.md", "# triage");
    write(root, "skills/solo.md", "# solo");
    write(root, "skills/not-a-skill/readme.txt", "ignored");
    write(root, "tasks/one-shots/2026-01-02-a.md", "one shot");
    write(root, "tasks/ongoing/b.md", "ongoing");
    write(root, "desk/_record/diary/2026-01-01.md", "dear diary");
    write(root, "desk/_record/notes/idea.md", "an idea");
    write(root, "arc/obligations/obl-1.json", "{}");
    write(root, "state/presence/self.json", "{}");
}

pub fn hash_tree(root: &Path) -> BTreeMap<String, String> {
    fn walk(dir: &Path, base: &Path, out: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, base, out);
            } else {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                let digest = Sha256::digest(fs::read(&path).unwrap());
                out.insert(rel, format!("{digest:x}"));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}
