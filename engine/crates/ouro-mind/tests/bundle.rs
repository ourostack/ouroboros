use crate::common::*;
use ouro_mind::diagnostics::codes;
use ouro_mind::{
    Bundle, BundleError, DeskKind, DeskRecord, LaneName, PSYCHE_FILES, RepairActor, Severity,
    expand_tilde,
};
use serde_json::json;
use tempfile::tempdir;

fn bundle_with(agent: serde_json::Value) -> (tempfile::TempDir, Bundle) {
    let dir = tempdir().unwrap();
    let root = dir.path().join("testagent.ouro");
    v1_bundle(&root, &agent);
    let bundle = Bundle::load(&root).unwrap();
    (dir, bundle)
}

fn codes_of(b: &Bundle) -> Vec<&str> {
    b.diagnostics().iter().map(|d| d.code.as_str()).collect()
}

#[test]
fn boots_a_synthetic_v1_bundle_with_every_directory() {
    let (_d, b) = bundle_with(agent_json());
    assert_eq!(b.agent.name, "testagent");
    assert_eq!(b.agent.phrases["tool"], vec!["on it"]);
    assert_eq!(b.agent.enabled_senses(), vec!["cli", "mail"]);
    assert_eq!(
        b.agent.vault.email.as_deref(),
        Some("testagent@example.invalid")
    );
    assert_eq!(
        b.agent.vault.server_url.as_deref(),
        Some("https://vault.example.invalid")
    );
    assert!(b.agent.desks.contains_key("main"));
    assert!(b.agent.provider_fallback.is_some());
    assert_eq!(b.agent.context.context_margin, 15);
    assert_eq!(b.agent.context.max_tokens, Some(120_000));
    assert_eq!(b.meta.as_ref().unwrap().engine.as_deref(), Some("v1"));
    assert_eq!(b.friends, vec!["friend-1.json"]);
    assert_eq!(b.tasks, vec!["one-shots/2026-01-02-a.md", "ongoing/b.md"]);
    let skills: Vec<_> = b.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(skills, vec!["solo", "triage"]);
    assert!(!b.has_errors(), "{:?}", b.diagnostics());
}

#[test]
fn a_bad_front_tool_does_not_silently_drop_the_rest() {
    let mut agent = agent_json();
    agent["frontTools"] = json!(["shell", 7]);
    let (_d, bundle) = bundle_with(agent);
    assert_eq!(bundle.agent.front_tools, None);
    let issue = bundle.diagnostic(codes::FRONT_TOOLS_INVALID).unwrap();
    assert!(issue.repair.contains("frontTools"));
    assert!(
        !bundle
            .diagnostics()
            .iter()
            .any(|d| d.code == codes::AGENT_JSON_KEY_UNREAD && d.message.contains("frontTools"))
    );
}

#[test]
fn legacy_lane_aliases_are_read_with_a_warning() {
    let (_d, b) = bundle_with(agent_json());
    assert_eq!(
        b.agent.lane(LaneName::Outward).provider.as_deref(),
        Some("anthropic")
    );
    assert_eq!(
        b.agent.lane(LaneName::Inner).model.as_deref(),
        Some("model-b")
    );
    assert!(b.agent.outward.from_legacy_alias && b.agent.inner.from_legacy_alias);
    let d = b.diagnostic(codes::LEGACY_LANE_ALIAS).unwrap();
    assert_eq!(d.severity, Severity::Warning);
    assert_eq!(d.actor, RepairActor::AgentRunnable);
}

#[test]
fn canonical_lanes_win_over_aliases_and_need_no_warning() {
    let mut a = agent_json();
    a["outward"] = json!({"provider": "p1", "model": "m1"});
    a["inner"] = json!({"provider": "p2", "model": "m2"});
    let (_d, b) = bundle_with(a);
    assert_eq!(b.agent.outward.provider.as_deref(), Some("p1"));
    assert!(!codes_of(&b).contains(&codes::LEGACY_LANE_ALIAS));
}

#[test]
fn missing_lane_and_missing_model_are_error_diagnostics() {
    let mut a = agent_json();
    a.as_object_mut().unwrap().remove("agentFacing");
    a["outward"] = json!({"provider": "p1", "model": "  "});
    let (_d, b) = bundle_with(a);
    let lane = b.diagnostic(codes::LANE_MISSING).unwrap();
    assert_eq!(
        (lane.severity, lane.actor),
        (Severity::Error, RepairActor::HumanChoice)
    );
    assert!(lane.message.contains("inner"));
    let model = b.diagnostic(codes::PROVIDER_MODEL_MISSING).unwrap();
    assert!(model.message.contains("outward") && model.message.contains("model"));
    assert!(!b.agent.inner.is_complete() && !b.agent.outward.is_complete());
}

#[test]
fn raw_secret_in_agent_json_is_an_error_that_never_echoes_the_value() {
    let secret = format!("sk-{}", "a".repeat(30));
    let mut a = agent_json();
    a["integrations"] = json!({"openai": {"apiKey": secret}});
    let (_d, b) = bundle_with(a);
    let d = b.diagnostic(codes::SECRET_IN_AGENT_JSON).unwrap();
    assert_eq!(d.severity, Severity::Error);
    assert!(d.message.contains("/integrations/openai/apiKey"));
    assert!(!d.message.contains(&secret) && !d.repair.contains(&secret));
}

#[test]
fn vault_coordinates_are_not_flagged_as_secrets() {
    let (_d, b) = bundle_with(agent_json());
    assert!(b.diagnostic(codes::SECRET_IN_AGENT_JSON).is_none());
}

#[test]
fn smtp_in_senses_mail_is_rejected_with_hosted_mailbox_guidance() {
    for patch in [
        json!({"enabled": true, "smtp": {"port": 2525}}),
        json!({"enabled": true, "embeddedListener": {"enabled": true}}),
    ] {
        let mut a = agent_json();
        a["senses"]["mail"] = patch;
        let (_d, b) = bundle_with(a);
        let d = b.diagnostic(codes::SMTP_REJECTED).unwrap();
        assert_eq!(
            (d.severity, d.actor),
            (Severity::Error, RepairActor::AgentRunnable)
        );
        assert!(d.message.contains("rejected"));
        assert!(d.repair.contains("ouro connect mail --agent testagent"));
        assert!(d.repair.contains("ouro-work-substrate") && d.repair.contains("sense-mail"));
    }
}

#[test]
fn disabled_smtp_is_not_flagged() {
    let mut a = agent_json();
    a["senses"]["mail"] = json!({"enabled": true, "smtp": {"enabled": false}});
    let (_d, b) = bundle_with(a);
    assert!(b.diagnostic(codes::SMTP_REJECTED).is_none());
}

#[test]
fn each_extracted_vertical_gets_a_plugin_diagnostic_and_keeps_its_data() {
    for vertical in ["sanctuary", "rsvp", "trips", "commerce"] {
        let mut a = agent_json();
        a["senses"][vertical] = json!({"enabled": true});
        let dir = tempdir().unwrap();
        let root = dir.path().join("testagent.ouro");
        v1_bundle(&root, &a);
        write(&root, &format!("{vertical}/data.json"), "{}");
        let before = hash_tree(&root);
        let b = Bundle::load(&root).unwrap();
        let d = b.diagnostic(codes::VERTICAL_PLUGIN_REQUIRED).unwrap();
        assert!(d.message.contains(vertical));
        assert!(d.message.contains("Agent Plugin 1.0"));
        assert!(d.message.contains("commit SHA") && d.message.contains("SHA-256"));
        assert!(d.message.contains("left untouched") && d.message.contains(vertical));
        assert!(d.repair.contains("--commit") && d.repair.contains("--sha256"));
        assert_eq!(d.actor, RepairActor::AgentRunnable);
        assert_eq!(hash_tree(&root), before);
    }
}

#[test]
fn verticals_are_found_in_integrations_and_top_level_flags() {
    let mut a = agent_json();
    a["integrations"] = json!({"trips": true});
    a["rsvpEnabled"] = json!(true);
    a["commerce"] = json!({"enabled": true});
    a["sanctuary"] = json!({"enabled": false});
    let (_d, b) = bundle_with(a);
    let found: Vec<_> = b
        .diagnostics()
        .iter()
        .filter(|d| d.code == codes::VERTICAL_PLUGIN_REQUIRED)
        .map(|d| d.message.clone())
        .collect();
    assert_eq!(found.len(), 3);
    assert!(!found.iter().any(|m| m.contains("`sanctuary`")));
}

#[test]
fn loading_never_mutates_or_adds_files() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("testagent.ouro");
    let mut a = agent_json();
    a["senses"]["mail"] = json!({"enabled": true, "smtp": true});
    a["senses"]["trips"] = json!({"enabled": true});
    v1_bundle(&root, &a);
    let before = hash_tree(&root);
    let b = Bundle::load(&root).unwrap();
    let _ = (b.diagnostics(), b.psyche.len());
    assert_eq!(hash_tree(&root), before);
    assert!(!root.join("state").join("sessions").exists());
}

#[test]
fn psyche_is_verbatim_in_fixed_order_and_missing_files_are_tolerated() {
    let (_d, b) = bundle_with(agent_json());
    let names: Vec<_> = b.psyche.iter().map(|p| p.name).collect();
    assert_eq!(
        names,
        vec!["SOUL.md", "IDENTITY.md", "LORE.md", "ASPIRATIONS.md"]
    );
    assert!(PSYCHE_FILES.iter().position(|n| *n == "TACIT.md") == Some(3));
    assert_eq!(b.psyche[0].content, "soul text\nline two\n");
    let missing = b.diagnostic(codes::PSYCHE_FILE_MISSING).unwrap();
    assert!(missing.message.contains("TACIT.md"));
    assert_eq!(missing.severity, Severity::Info);
}

#[test]
fn habits_parse_frontmatter_and_keep_the_body() {
    let (_d, b) = bundle_with(agent_json());
    let h = &b.habits[0];
    assert_eq!(h.file, "morning.md");
    assert_eq!(h.title, "Morning check");
    assert_eq!(h.cadence.as_deref(), Some("daily"));
    assert_eq!(h.last_run.as_deref(), Some("2026-01-01T08:00:00Z"));
    assert_eq!(h.status.as_deref(), Some("active"));
    assert_eq!(h.body, "Look at the inbox.\n");
}

#[test]
fn habit_without_frontmatter_is_kept_whole_with_a_warning() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("testagent.ouro");
    v1_bundle(&root, &agent_json());
    write(&root, "habits/plain.md", "just words\r\nno header");
    let b = Bundle::load(&root).unwrap();
    let plain = b.habits.iter().find(|h| h.file == "plain.md").unwrap();
    assert_eq!(plain.title, "plain");
    assert_eq!(plain.body, "just words\r\nno header");
    assert!(b.diagnostic(codes::HABIT_FRONTMATTER_MISSING).is_some());
}

#[test]
fn habit_frontmatter_with_crlf_endings_parses() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("testagent.ouro");
    v1_bundle(&root, &agent_json());
    write(
        &root,
        "habits/win.md",
        "---\r\ntitle: Win\r\ncadence: weekly\r\n---\r\nbody\r\n",
    );
    let b = Bundle::load(&root).unwrap();
    let h = b.habits.iter().find(|h| h.file == "win.md").unwrap();
    assert_eq!(
        (h.title.as_str(), h.cadence.as_deref()),
        ("Win", Some("weekly"))
    );
    assert_eq!(h.body, "body\r\n");
}

#[test]
fn an_invalid_context_margin_falls_back_to_the_default_with_an_error() {
    for bad in [json!(101), json!(-1), json!("20"), json!(12.5)] {
        let mut a = agent_json();
        a["context"] = json!({"contextMargin": bad});
        let (_d, b) = bundle_with(a);
        assert!(b.diagnostic(codes::CONTEXT_SETTINGS_INVALID).is_some());
        assert_eq!(b.agent.context.context_margin, 50);
    }
}

#[test]
fn the_now_board_reads_what_the_agent_sets() {
    let mut a = agent_json();
    a["context"] = json!({"nowBoardHours": 12});
    let (_d, b) = bundle_with(a);
    assert_eq!(b.agent.context.now_board_hours, 12);

    let mut a = agent_json();
    a["context"] = json!({"nowBoardHours": "all day"});
    let (_d, b) = bundle_with(a);
    assert!(b.diagnostic(codes::CONTEXT_SETTINGS_INVALID).is_some());
    assert_eq!(b.agent.context.now_board_hours, 3);
}

#[test]
fn defaults_apply_without_context_and_provider_fallback_is_opt_in() {
    let mut a = agent_json();
    a.as_object_mut().unwrap().remove("context");
    a.as_object_mut().unwrap().remove("providerFallback");
    let (_d, b) = bundle_with(a);
    assert_eq!(b.agent.context.context_margin, 50);
    assert_eq!(b.agent.context.max_tokens, None);
    assert!(b.agent.provider_fallback.is_none());
}

#[test]
fn legacy_engine_marker_is_informational_and_rust_v2_is_silent() {
    let (_d, b) = bundle_with(agent_json());
    assert_eq!(
        b.diagnostic(codes::ENGINE_MARKER_LEGACY).unwrap().severity,
        Severity::Info
    );
    let dir = tempdir().unwrap();
    let root = dir.path().join("testagent.ouro");
    v1_bundle(&root, &agent_json());
    write(
        &root,
        "bundle-meta.json",
        r#"{"engine":"rust-v2","schemaRevision":4}"#,
    );
    let b = Bundle::load(&root).unwrap();
    assert!(b.diagnostic(codes::ENGINE_MARKER_LEGACY).is_none());
    write(&root, "bundle-meta.json", "not json");
    let b = Bundle::load(&root).unwrap();
    assert!(b.diagnostic(codes::BUNDLE_META_INVALID).is_some() && b.meta.is_none());
}

#[test]
fn load_errors_are_explicit() {
    let dir = tempdir().unwrap();
    assert!(matches!(
        Bundle::load(dir.path().join("nope.ouro")),
        Err(BundleError::NotADirectory { .. })
    ));
    assert!(matches!(
        Bundle::load(dir.path()),
        Err(BundleError::MissingAgentJson { .. })
    ));
    write(dir.path(), "agent.json", "{ broken");
    assert!(matches!(
        Bundle::load(dir.path()),
        Err(BundleError::InvalidJson { .. })
    ));
    write(dir.path(), "agent.json", "[1]");
    assert!(matches!(
        Bundle::load(dir.path()),
        Err(BundleError::NotAnObject { .. })
    ));
}

#[test]
fn tilde_expands_to_home_and_rejects_other_users() {
    // Tilde expansion helper expands ~ and ~/... cleanly and rejects ~user.
    let home = std::path::Path::new("/Users/example");
    assert_eq!(expand_tilde("~/code", Some(home)), Some(home.join("code")));
    assert_eq!(expand_tilde("~", Some(home)), Some(home.to_path_buf()));
    assert_eq!(expand_tilde("~other/code", Some(home)), None);
}

#[test]
fn name_falls_back_to_the_directory_name() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("fallback.ouro");
    let mut a = agent_json();
    a.as_object_mut().unwrap().remove("name");
    v1_bundle(&root, &a);
    assert_eq!(Bundle::load(&root).unwrap().agent.name, "fallback");
}

#[test]
fn desk_record_reads_and_appends_without_touching_existing_content() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("testagent.ouro");
    v1_bundle(&root, &agent_json());
    let desk = DeskRecord::new(&root);
    let diary = desk.entries(DeskKind::Diary).unwrap();
    assert_eq!(
        (diary[0].name.as_str(), diary[0].content.as_str()),
        ("2026-01-01.md", "dear diary")
    );

    desk.append(DeskKind::Diary, "2026-01-02", "second day")
        .unwrap();
    desk.append(DeskKind::Diary, "2026-01-02", "later\n")
        .unwrap();
    desk.append(DeskKind::Notes, "idea.md", "more").unwrap();
    let diary = desk.entries(DeskKind::Diary).unwrap();
    assert_eq!(diary.len(), 2);
    assert_eq!(diary[1].content, "second day\nlater\n");
    assert_eq!(
        desk.entries(DeskKind::Notes).unwrap()[0].content,
        "an ideamore\n"
    );
    assert_eq!(
        std::fs::read_to_string(
            root.join("desk")
                .join("_record")
                .join("diary")
                .join("2026-01-01.md")
        )
        .unwrap(),
        "dear diary"
    );
}

#[test]
fn desk_record_rejects_path_traversal_and_reads_empty_when_absent() {
    let dir = tempdir().unwrap();
    let desk = DeskRecord::new(dir.path());
    assert!(desk.entries(DeskKind::Notes).unwrap().is_empty());
    for bad in ["../x", "a/b", "a\\b", "", ".hidden", "c:evil"] {
        assert!(desk.append(DeskKind::Notes, bad, "x").is_err(), "{bad}");
    }
    assert!(!dir.path().join("desk").exists());
}

#[test]
fn lane_parses_optional_max_tokens_effort_and_thinking() {
    let mut a = agent_json();
    a["outward"] = json!({
        "provider": "anthropic",
        "model": "claude-opus-5.5",
        "maxTokens": 32768,
        "effort": "high",
        "thinking": "adaptive"
    });
    a["inner"] = json!({
        "provider": "openai",
        "model": "gpt-5.6",
        "max_tokens": 16384,
        "reasoningEffort": "xhigh",
        "thinking": {"type": "enabled", "budgetTokens": 8192}
    });
    let (_d, b) = bundle_with(a);
    assert!(!b.has_errors(), "{:?}", b.diagnostics());
    assert_eq!(b.agent.outward.max_tokens, Some(32_768));
    assert_eq!(b.agent.outward.effort, Some(ouro_core::Effort::High));
    assert_eq!(
        b.agent.outward.thinking,
        Some(ouro_core::ThinkingConfig {
            adaptive: true,
            budget_tokens: None,
        })
    );
    assert_eq!(b.agent.inner.max_tokens, Some(16_384));
    assert_eq!(b.agent.inner.effort, Some(ouro_core::Effort::Xhigh));
    assert_eq!(
        b.agent.inner.thinking,
        Some(ouro_core::ThinkingConfig {
            adaptive: false,
            budget_tokens: Some(8_192),
        })
    );
}

#[test]
fn invalid_lane_options_and_context_window_bounds_emit_non_blocking_diagnostics() {
    let mut a = agent_json();
    a["outward"] = json!({
        "provider": "anthropic",
        "model": "claude-sonnet-5",
        "maxTokens": 0,
        "effort": "turbo",
        "thinking": "unknown-mode"
    });
    a["inner"] = json!({
        "provider": "openai",
        "model": "gpt-5",
        "thinking": false
    });
    a["context"] = json!({"maxTokens": 0});
    let (_d, b) = bundle_with(a);
    assert!(!b.has_errors(), "{:?}", b.diagnostics());
    assert_eq!(b.agent.outward.max_tokens, None);
    assert_eq!(b.agent.outward.effort, None);
    assert_eq!(b.agent.outward.thinking, None);
    assert_eq!(b.agent.context.max_tokens, None);
    assert!(b.diagnostic(codes::LANE_OPTION_INVALID).is_some());

    let mut small = agent_json();
    small["context"] = json!({"maxTokens": 8000});
    let (_d2, b2) = bundle_with(small);
    assert!(!b2.has_errors());
    assert_eq!(b2.agent.context.max_tokens, Some(8_000));
    assert_eq!(
        b2.diagnostic(codes::CONTEXT_WINDOW_SMALL).unwrap().severity,
        Severity::Info
    );
}

#[test]
fn keys_the_engine_does_not_read_each_get_a_warning() {
    let (_dir, b) = bundle_with(serde_json::json!({
        "outward": {"provider": "anthropic", "model": "claude-x"},
        "inner": {"provider": "anthropic", "model": "claude-x"},
        "context": {"maxTokens": 200000, "contextMargin": 20, "softCompactionRatio": 0.72},
        "reflection": {"auto": true},
        "sync": {"enabled": true},
        "tripsEnabled": false,
        "version": 2,
        "enabled": true,
    }));
    let unread: Vec<&str> = b
        .diagnostics()
        .iter()
        .filter(|d| d.code == codes::AGENT_JSON_KEY_UNREAD)
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(
        unread,
        vec![
            "`reflection` in agent.json is not read by this engine and does nothing",
            "`context.softCompactionRatio` in agent.json is not read by this engine and does nothing",
        ]
    );
    assert!(!b.has_errors(), "an unread key is a warning, never a stop");
}

#[test]
fn auto_update_is_on_unless_agent_json_turns_it_off() {
    let (_d, b) = bundle_with(agent_json());
    assert!(b.agent.auto_update);
    assert!(!codes_of(&b).contains(&codes::AGENT_JSON_KEY_UNREAD));

    let mut off = agent_json();
    off["autoUpdate"] = json!(false);
    let (_d, b) = bundle_with(off);
    assert!(!b.agent.auto_update);
    assert!(!codes_of(&b).contains(&codes::AGENT_JSON_KEY_UNREAD));

    let mut odd = agent_json();
    odd["autoUpdate"] = json!("yes");
    let (_d, b) = bundle_with(odd);
    assert!(!b.agent.auto_update, "a value it can't read holds updates");
    assert!(codes_of(&b).contains(&codes::AUTO_UPDATE_INVALID));
    assert!(!b.has_errors());
}

#[test]
fn a_seal_that_cannot_be_read_is_a_warning_and_a_good_one_is_not() {
    for (sealed, warned) in [
        (json!({"acme": ["tenant:ab-1"]}), false),
        (json!({"acme": "teams:a"}), true),
    ] {
        let mut config = agent_json();
        config["sealed"] = sealed;
        let (_d, b) = bundle_with(config);
        assert_eq!(codes_of(&b).contains(&codes::SEALED_INVALID), warned);
        assert!(!codes_of(&b).contains(&codes::AGENT_JSON_KEY_UNREAD));
        assert!(!b.has_errors());
    }
}
