//! Synthetic `.ouro` bundle fixtures shaped like long-lived personal agents.
//!
//! Contains strictly synthetic persona, friend, habit, skill, task, desk, and nested v1
//! `arc/` data — zero personal or household data.

use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct FixtureOptions {
    /// Use legacy `humanFacing`/`agentFacing` keys instead of canonical `outward`/`inner`.
    pub legacy_lane_aliases: bool,
    /// Enable legacy embedded SMTP listener (for migration diagnostic evals).
    pub enable_smtp: bool,
    /// Enable one or more extracted verticals (`sanctuary`, `rsvp`, `trips`, `commerce`).
    pub extracted_verticals: Vec<String>,
    /// Include an intentionally corrupt JSON record under `arc/` to test quarantine.
    pub include_corrupt_arc: bool,
}

fn write(root: &Path, rel: &str, text: &str) -> io::Result<()> {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, text)
}

/// Materializes a complete synthetic `.ouro` bundle under `parent/<name>.ouro`.
pub fn create_synthetic_bundle(
    parent: &Path,
    name: &str,
    opts: &FixtureOptions,
) -> io::Result<PathBuf> {
    let root = parent.join(format!("{name}.ouro"));
    std::fs::create_dir_all(&root)?;

    let mut agent = if opts.legacy_lane_aliases {
        json!({
            "name": name,
            "humanFacing": { "provider": "synthetic", "model": "synthetic-outward-1" },
            "agentFacing": { "provider": "synthetic", "model": "synthetic-inner-1" },
            "context": { "soft_compaction_ratio": 0.72, "hard": 0.92 },
            "phrases": {
                "thinking": ["considering the details..."],
                "followup": ["circling back on this"]
            },
            "senses": {
                "cli": { "enabled": true },
                "ahp": { "enabled": true },
                "teams": { "enabled": false }
            },
            "vault": {
                "serverUrl": "https://vault.example.test",
                "email": "agent-synth@example.test"
            }
        })
    } else {
        json!({
            "name": name,
            "outward": { "provider": "synthetic", "model": "synthetic-outward-1" },
            "inner": { "provider": "synthetic", "model": "synthetic-inner-1" },
            "context": { "soft_compaction_ratio": 0.72, "hard": 0.92 },
            "phrases": {
                "thinking": ["considering the details..."],
                "followup": ["circling back on this"]
            },
            "senses": {
                "cli": { "enabled": true },
                "ahp": { "enabled": true },
                "teams": { "enabled": false }
            },
            "vault": {
                "serverUrl": "https://vault.example.test",
                "email": "agent-synth@example.test"
            }
        })
    };

    if opts.enable_smtp
        && let Some(obj) = agent.as_object_mut()
    {
        obj.insert("smtp".into(), json!({ "enabled": true, "port": 2525 }));
    }

    if !opts.extracted_verticals.is_empty()
        && let Some(obj) = agent.as_object_mut()
    {
        let mut integrations = serde_json::Map::new();
        for vertical in &opts.extracted_verticals {
            integrations.insert(vertical.clone(), json!({ "enabled": true }));
            write(
                &root,
                &format!("{vertical}/sample.json"),
                &json!({"synthetic": true, "vertical": vertical}).to_string(),
            )?;
        }
        obj.insert("integrations".into(), Value::Object(integrations));
    }

    write(&root, ".gitignore", "state/\n")?;
    write(
        &root,
        "agent.json",
        &serde_json::to_string_pretty(&agent).unwrap_or_else(|_| agent.to_string()),
    )?;
    write(
        &root,
        "bundle-meta.json",
        &json!({ "engine": "v1-ts", "schemaRevision": 1 }).to_string(),
    )?;

    // psyche/ (all 5 canonical files)
    write(
        &root,
        "psyche/SOUL.md",
        "# Soul\nKeep promises, verify before relaying, and protect durable continuity.\n",
    )?;
    write(
        &root,
        "psyche/IDENTITY.md",
        "# Identity\nSynthetic evaluation persona used exclusively for automated verification.\n",
    )?;
    write(
        &root,
        "psyche/LORE.md",
        "# Lore\nFormed in a clean-room benchmark harness to test bundle portability.\n",
    )?;
    write(
        &root,
        "psyche/TACIT.md",
        "# Tacit\nPrefer concise status lines and explicit verification steps.\n",
    )?;
    write(
        &root,
        "psyche/ASPIRATIONS.md",
        "# Aspirations\nZero dropped commitments across compaction or restarts.\n",
    )?;

    // friends/
    write(
        &root,
        "friends/friend-alex.json",
        &json!({
            "id": "friend-alex",
            "name": "Alex Synthetic",
            "trustLevel": "family",
            "externalIds": [{ "provider": "ahp", "externalId": "alex-synth-1" }]
        })
        .to_string(),
    )?;
    write(
        &root,
        "friends/friend-sam.json",
        &json!({
            "id": "friend-sam",
            "name": "Sam Synthetic",
            "trustLevel": "friend",
            "externalIds": [{ "provider": "teams", "externalId": "sam-synth-2" }]
        })
        .to_string(),
    )?;

    // habits/
    write(
        &root,
        "habits/morning-brief.md",
        "---\ntitle: Morning Brief\ncadence: daily\nlastRun: 2026-12-01T08:00:00Z\nstatus: active\n---\nSummarize open obligations and pending tasks.\n",
    )?;
    write(
        &root,
        "habits/weekly-review.md",
        "---\ntitle: Weekly Review\ncadence: weekly\nlastRun: 2026-11-30T17:00:00Z\nstatus: active\n---\nConsolidate diary notes into durable insights.\n",
    )?;

    // skills/
    write(
        &root,
        "skills/research-notes/SKILL.md",
        "# Research Notes\nCollect verified citations before summarizing.\n",
    )?;
    write(
        &root,
        "skills/release-checklist.md",
        "# Release Checklist\nVerify build, tests, and lockfile integrity.\n",
    )?;

    // tasks/
    write(
        &root,
        "tasks/one-shot/triage-backlog.md",
        "# Triage Backlog\nReview synthetic backlog items.\n",
    )?;
    write(
        &root,
        "tasks/ongoing/keep-docs-current.md",
        "# Keep Docs Current\nAlign docs with schema updates.\n",
    )?;

    // desk/_record/
    write(
        &root,
        "desk/_record/diary/2026-12-01.md",
        "- Verified synthetic workspace initialization.\n",
    )?;
    write(
        &root,
        "desk/_record/notes/project-alpha.md",
        "# Project Alpha\nTarget latency: <= 25ms p95.\n",
    )?;

    // Legacy v1 nested arc/ tree (every documented RFC §3 path)
    write(
        &root,
        "arc/obligations/obl-001.json",
        &json!({
            "id": "obl-001",
            "status": "pending",
            "title": "Confirm synthetic milestone readiness with Alex"
        })
        .to_string(),
    )?;
    write(
        &root,
        "arc/obligations/obl-002.json",
        &json!({
            "id": "obl-002",
            "status": "fulfilled",
            "title": "Archive completed quarterly summary"
        })
        .to_string(),
    )?;
    write(
        &root,
        "arc/obligations/inner/inner-001.json",
        &json!({
            "id": "inner-001",
            "status": "pending",
            "title": "Follow up on inner reflection note"
        })
        .to_string(),
    )?;
    write(
        &root,
        "arc/cares/care-001.json",
        &json!({
            "id": "care-001",
            "status": "active",
            "title": "Track project-alpha reliability metrics"
        })
        .to_string(),
    )?;
    write(
        &root,
        "arc/intentions/int-001.json",
        &json!({
            "id": "int-001",
            "status": "open",
            "title": "Keep compaction summaries faithful to file paths"
        })
        .to_string(),
    )?;
    write(
        &root,
        "arc/episodes/ep-001.json",
        &json!({
            "id": "ep-001",
            "summary": "Completed clean synthetic migration rehearsal"
        })
        .to_string(),
    )?;
    write(
        &root,
        "arc/packets/pkt-001.json",
        &json!({
            "id": "pkt-001",
            "title": "Synthetic review packet",
            "status": "open"
        })
        .to_string(),
    )?;
    write(
        &root,
        "arc/evolution/cases/case-001.json",
        &json!({
            "id": "case-001",
            "title": "Compaction retention case",
            "status": "open"
        })
        .to_string(),
    )?;
    write(
        &root,
        "arc/evolution/traces/case-001.jsonl",
        "{\"step\":1,\"outcome\":\"flush_ran\"}\n{\"step\":2,\"outcome\":\"summary_kept\"}\n",
    )?;
    write(
        &root,
        "arc/flight-recorder/events/2026-12-01.jsonl",
        "{\"event\":\"turn_start\",\"seq\":1}\n{\"event\":\"turn_end\",\"seq\":2}\n",
    )?;
    write(
        &root,
        "arc/flight-recorder/habit-receipts/run-001.json",
        &json!({
            "id": "run-001",
            "habit": "morning-brief",
            "status": "completed"
        })
        .to_string(),
    )?;
    write(
        &root,
        "arc/flight-recorder/context-loss-sentinel/sent-001.json",
        &json!({
            "id": "sent-001",
            "compactions": 1,
            "lostFacts": 0
        })
        .to_string(),
    )?;
    write(
        &root,
        "arc/flight-recorder/latest.json",
        &json!({ "day": "2026-12-01", "regenerated": true }).to_string(),
    )?;
    write(
        &root,
        "arc/claims/claim-001.json",
        &json!({ "id": "claim-001", "topic": "build" }).to_string(),
    )?;
    write(
        &root,
        "arc/awaiting/habits/hab-001.json",
        &json!({ "id": "hab-001", "habit": "weekly-review" }).to_string(),
    )?;
    write(
        &root,
        "arc/history/hist-001.json",
        &json!({ "id": "hist-001", "entries": 3 }).to_string(),
    )?;
    write(
        &root,
        "arc/friends/state/st-001.json",
        &json!({ "id": "st-001", "friend": "friend-alex" }).to_string(),
    )?;
    write(
        &root,
        "arc/tasks/task-001.json",
        &json!({ "id": "task-001", "status": "open" }).to_string(),
    )?;
    write(
        &root,
        "state/presence/self.json",
        &json!({ "status": "available", "activity": "idle" }).to_string(),
    )?;

    if opts.include_corrupt_arc {
        write(
            &root,
            "arc/obligations/corrupt-v1.json",
            "{ \"id\": \"corrupt-v1\", \"status\": ",
        )?;
    }

    Ok(root)
}
