use ouro_core::{ToolCall, ToolContext, ToolExecutor, Trust};
use ouro_hands::skills::{
    Skill, SkillRegistry, SkillTools, Source, load_bundle_skills_lenient, parse_legacy_skill,
};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::sync::Arc;

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn ctx(trust: Trust) -> ToolContext {
    ToolContext {
        bundle_id: "b".into(),
        session_id: "s".into(),
        trust,
        approved: false,
        subagent_depth: 0,
        action_key: None,
        room_bytes: None,
    }
}

#[test]
fn lenient_bundle_skills_loads_frontmatter_and_legacy_markdown_without_dropping_on_bad_file() {
    let dir = tempfile::tempdir().unwrap();
    let skills_dir = dir.path().join("skills");

    // 1. Strict Agent Plugins 1.0 skill.
    write(
        &skills_dir,
        "modern-skill/SKILL.md",
        "---\nname: modern-skill\ndescription: Modern structured skill.\nallowed-tools: read_file, grep\n---\nFollow modern steps.\n",
    );
    // 2. Legacy v1 flat plain-markdown skill (no frontmatter).
    write(
        &skills_dir,
        "diagnose-broken-remote.md",
        "# diagnose-broken-remote\n\nBroken-remote fires when git remote rejects auth.\n\n## Steps\nCheck URL.\n",
    );
    // 3. Legacy subdirectory SKILL.md without frontmatter.
    write(
        &skills_dir,
        "legacy-dir-skill/SKILL.md",
        "# Legacy Dir\n\nPlain markdown inside a subdirectory.\n",
    );
    // 4. Legacy flat file with extra non-standard frontmatter keys.
    write(
        &skills_dir,
        "extra-frontmatter.md",
        "---\ntags: ops\ndescription: Handles ops checks.\n---\nRun ops checks.\n",
    );
    // 5. Invalid non-UTF-8 file must be skipped with a note instead of dropping valid skills.
    fs::write(skills_dir.join("corrupt.md"), [0xff, 0xfe, 0x00]).unwrap();
    // 6. README.md is ignored.
    write(&skills_dir, "README.md", "# Skills readme\n");

    #[cfg(unix)]
    {
        let outside = tempfile::tempdir().unwrap();
        write(outside.path(), "escape.md", "# Escape\n");
        std::os::unix::fs::symlink(
            outside.path().join("escape.md"),
            skills_dir.join("escape.md"),
        )
        .unwrap();
    }

    let loaded = load_bundle_skills_lenient(&skills_dir);
    assert!(
        !loaded.notes.is_empty(),
        "expected diagnostic note for corrupt/legacy files"
    );

    let mut reg = SkillRegistry::builder().with_builtin().build().unwrap();
    let conflicts = reg.merge_bundle_skills(loaded.skills);
    assert!(conflicts.is_empty(), "{conflicts:?}");

    let names: Vec<&str> = reg.list().map(|s| s.name.as_str()).collect();
    assert!(names.contains(&"skill-management"), "{names:?}");
    assert!(names.contains(&"modern-skill"), "{names:?}");
    assert!(names.contains(&"diagnose-broken-remote"), "{names:?}");
    assert!(names.contains(&"legacy-dir-skill"), "{names:?}");
    assert!(names.contains(&"extra-frontmatter"), "{names:?}");
    assert!(!names.contains(&"corrupt"), "{names:?}");
    assert!(!names.contains(&"escape"), "{names:?}");
    assert!(!names.contains(&"README"), "{names:?}");

    let legacy = reg.get("diagnose-broken-remote").unwrap();
    assert_eq!(legacy.source, Source::Bundle);
    assert!(legacy.description.contains("Broken-remote fires"));
    assert!(legacy.body.contains("Check URL."));

    // Exercise SkillTools (`list_skills` and `load_skill`) at Stranger trust (read-only).
    let tools = SkillTools::new(Arc::new(reg));
    let listed = tools.execute(
        &ToolCall {
            id: "c1".into(),
            name: "list_skills".into(),
            input: json!({}),
        },
        &ctx(Trust::Stranger),
    );
    assert!(!listed.is_error, "{}", listed.content);
    let listed_json: Value = serde_json::from_str(&listed.content).unwrap();
    assert_eq!(listed_json["count"], 6);

    let filtered = tools.execute(
        &ToolCall {
            id: "c2".into(),
            name: "list_skills".into(),
            input: json!({"filter": "remote"}),
        },
        &ctx(Trust::Stranger),
    );
    let filtered_json: Value = serde_json::from_str(&filtered.content).unwrap();
    assert_eq!(filtered_json["count"], 1);
    assert_eq!(filtered_json["skills"][0]["name"], "diagnose-broken-remote");

    let loaded_out = tools.execute(
        &ToolCall {
            id: "c3".into(),
            name: "load_skill".into(),
            input: json!({"name": "diagnose-broken-remote"}),
        },
        &ctx(Trust::Stranger),
    );
    assert!(!loaded_out.is_error, "{}", loaded_out.content);
    assert!(
        loaded_out
            .content
            .contains("# Skill: diagnose-broken-remote")
    );
    assert!(loaded_out.content.contains("Check URL."));

    let missing = tools.execute(
        &ToolCall {
            id: "c4".into(),
            name: "load_skill".into(),
            input: json!({"name": "nonexistent"}),
        },
        &ctx(Trust::Friend),
    );
    assert!(missing.is_error);
    assert!(missing.content.contains("available skills:"));
}

#[test]
fn parse_legacy_skill_handles_heading_only_and_bom() {
    let s = parse_legacy_skill("solo", "\u{feff}# Only Heading\n", Source::Bundle);
    assert_eq!(s.name, "solo");
    assert_eq!(s.description, "Only Heading");
}

#[test]
fn parse_legacy_skill_extracts_clean_descriptions_without_markdown_noise_or_midword_clipping() {
    // 1. List-only skill strips numbered/bullet prefixes and inline markdown formatting.
    let numbered = parse_legacy_skill(
        "deploy-check",
        "# Deploy Check\n\n## Steps\n1. **Verify `git_status`** using [deploy docs](https://example.com) before pushing.\n2. Run smoke checks.\n",
        Source::Bundle,
    );
    assert_eq!(
        numbered.description,
        "Verify git_status using deploy docs before pushing."
    );

    let bulleted = parse_legacy_skill(
        "triage",
        "# Triage\n\n- **Check alerts** for _active_ incidents first.\n- Escalate if urgent.\n",
        Source::Bundle,
    );
    assert_eq!(
        bulleted.description,
        "Check alerts for active incidents first."
    );

    // 2. Multi-sentence prose > 200 chars snaps to a complete sentence boundary cleanly.
    let multi_sentence = parse_legacy_skill(
        "ops-digest",
        "# Ops Digest\n\nMonitors incoming alerts and routes urgent incidents to the on-call engineer. Also archives resolved tickets, generates weekly digests, updates escalation schedules, and synchronizes status across multiple downstream dashboards beyond what default rules handle.\n",
        Source::Bundle,
    );
    assert_eq!(
        multi_sentence.description,
        "Monitors incoming alerts and routes urgent incidents to the on-call engineer."
    );

    // 3. Single long sentence > 200 chars truncates on a word boundary with `…` (never mid-word).
    let long_sentence = parse_legacy_skill(
        "deep-repair",
        "# Deep Repair\n\nWalks through diagnosing and repairing broken git remotes, expired credentials, mismatched SSH keys, divergent upstream tracking branches, detached HEAD states, and corrupted packfiles across every worktree beyond the standard quick-fix flow.\n",
        Source::Bundle,
    );
    assert!(
        long_sentence.description.ends_with('…'),
        "expected ellipsis: {}",
        long_sentence.description
    );
    assert!(
        long_sentence.description.chars().count() <= 200,
        "too long: {}",
        long_sentence.description.chars().count()
    );
    assert!(
        !long_sentence.description.contains("beyond"),
        "should not clip mid-sentence around 'beyond': {}",
        long_sentence.description
    );
    // Ensure the last word before `…` was not cut mid-word.
    let before_ellipsis = long_sentence.description.trim_end_matches('…');
    assert!(
        long_sentence.body.contains(&format!("{before_ellipsis} "))
            || long_sentence.body.contains(&format!("{before_ellipsis},")),
        "truncated mid-word: {before_ellipsis}"
    );
}

#[test]
fn instructions_give_the_first_words_of_when_a_skill_is_for() {
    let line = |description: &str| {
        let text = format!("---\nname: s\ndescription: {description}\n---\nDo it.\n");
        let skill = Skill::parse(&text, Source::Bundle).unwrap();
        skill.prompt_line()
    };
    for (description, want) in [
        ("Files receipts.", "Files receipts."),
        (
            "Use when asked to list, create, edit, remove, or install skills or Agent Plugins.",
            "list, create, edit, remove, or install…",
        ),
        (
            "Use before sending anything in a person's name, to anyone.",
            "before sending anything in a person's name…",
        ),
        (
            "Use when a deck is dull or cluttered. Not for documents.",
            "a deck is dull or cluttered…",
        ),
        (
            "Useful notes on how the orchard's water pumps are kept running.",
            "Useful notes on how the orchard's water…",
        ),
    ] {
        assert_eq!(line(description), format!("- s: {want}"));
    }
}
