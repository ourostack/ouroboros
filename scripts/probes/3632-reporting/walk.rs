#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod independent_3632 {
    use ouro_core::{ManualClock, redact::SecretRedactor};
    use ouro_daemon::credentials::{
        CredentialManager, KeychainBackend, MemoryKeychain, MemoryVaultBackend, VaultSecretBackend,
    };
    use ouro_mind::Bundle;
    use ouro_providers::{
        BuildContext, FakeResponse, FakeTransport, RecordingSleeper, TransportError,
    };
    use serde_json::{Value, json};
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use std::time::Instant;

    const TAG: &str = "RELEASE_TAG";
    const COMMIT: &str = "RELEASE_COMMIT";
    const OLD: bool = false;
    const PROVIDER: &str = "github-copilot";
    const ITEM: &str = "providers/github-copilot";
    const LOCAL: &str =
        r#"{"githubToken":"fictional-local","baseUrl":"https://local-fixture.invalid"}"#;
    const BACKUP: &str =
        r#"{"githubToken":"fictional-backup","baseUrl":"https://backup-fixture.invalid"}"#;
    const NEWER: &str =
        r#"{"githubToken":"fictional-newer","baseUrl":"https://backup-fixture.invalid"}"#;

    // RELEASE_ADAPTER

    fn walk(
        case: &str,
        response: Result<FakeResponse, TransportError>,
        concurrent: bool,
    ) -> Vec<crate::doctor_report::Line> {
        let started = Instant::now();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("fable.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(
            root.join("psyche").join("SOUL.md"),
            "Fictional evaluator only.",
        )
        .unwrap();
        std::fs::write(
            root.join("agent.json"),
            json!({
                "name": "fable",
                "desk": false,
                "outward": {"provider": PROVIDER, "model": "m1"},
                "inner": {"provider": PROVIDER, "model": "m2"},
                "senses": {},
            })
            .to_string(),
        )
        .unwrap();
        let bundle = Bundle::load(&root).unwrap();
        let keychain = Arc::new(MemoryKeychain::new());
        let vault = Arc::new(MemoryVaultBackend::new());
        vault.set_secret(ITEM, "apiKey", BACKUP).unwrap();
        let redactor = Arc::new(SecretRedactor::new());
        let reader =
            CredentialManager::new("fable", redactor.clone()).with_keychain(keychain.clone());
        reader.store(PROVIDER, LOCAL).unwrap();
        let snapshot = Arc::new(Barrier::new(2));
        let saved = Arc::new(Barrier::new(2));
        let first = Arc::new(AtomicBool::new(true));
        let saves = Arc::new(AtomicUsize::new(0));
        let reader = Arc::new(
            reader
                .with_provider_vault(Arc::new({
                    let vault = vault.clone();
                    let snapshot = snapshot.clone();
                    let saved = saved.clone();
                    move |provider| {
                        if provider != PROVIDER {
                            return Ok(None);
                        }
                        let copy = vault.get_secret(ITEM, "apiKey")?;
                        if concurrent && first.swap(false, Ordering::SeqCst) {
                            snapshot.wait();
                            saved.wait();
                        }
                        Ok(copy.map(Into::into))
                    }
                }))
                .with_provider_vault_save(Arc::new({
                    let saves = saves.clone();
                    move |_, _| {
                        saves.fetch_add(1, Ordering::SeqCst);
                        Err("reporter attempted a forbidden save".into())
                    }
                })),
        );
        let clock = Arc::new(ManualClock::new(1_000));
        let lanes = Arc::new(FakeTransport::new());
        lanes.route(
            "/models",
            FakeResponse::json(
                200,
                &json!({"data":[
                    {"id":"m1","supported_endpoints":["/chat/completions"]},
                    {"id":"m2","supported_endpoints":["/chat/completions"]},
                ]}),
            ),
        );
        lanes.route(
            "/chat/completions",
            FakeResponse::sse(
                "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            ),
        );
        let probes = ouro_daemon::providers::probe_lane_models(
            &bundle.agent,
            &|_, _| true,
            &reader,
            lanes.clone(),
            clock.clone(),
            Arc::new(RecordingSleeper::advancing(clock.clone())),
            &redactor,
        );
        assert_eq!(probes.len(), 2);
        assert!(
            probes.iter().all(|probe| probe.answered.is_ok()),
            "{probes:?}"
        );
        let requests = lanes.requests();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.url.ends_with("/chat/completions"))
                .count(),
            2
        );
        assert!(requests.iter().all(|request| {
            request.url.starts_with("https://local-fixture.invalid/")
                && request.header("authorization") == Some("Bearer fictional-local")
        }));
        let transport = Arc::new(FakeTransport::new());
        match response {
            Ok(response) => {
                transport.push(response);
            }
            Err(error) => {
                transport.push_error(error);
            }
        }
        let ctx = BuildContext {
            transport: transport.clone(),
            clock,
            sink: Arc::new(ouro_core::telemetry::NullSink),
        };
        let writer = concurrent.then(|| {
            let vault = vault.clone();
            std::thread::spawn(move || {
                snapshot.wait();
                vault.set_secret(ITEM, "apiKey", NEWER).unwrap();
                saved.wait();
            })
        });
        let mut data = collect(&bundle, &reader, &ctx);
        if let Some(writer) = writer {
            writer.join().unwrap();
        }
        let lane = |lane: &ouro_mind::Lane| {
            json!({
                "provider": lane.provider,
                "model": lane.model,
                "complete": lane.is_complete(),
            })
        };
        data["lanes"] = json!({
            "outward": lane(&bundle.agent.outward),
            "inner": lane(&bundle.agent.inner),
        });
        data["probe"] = json!({"lanes": probes.iter().map(|probe| json!({
            "lane": probe.lane,
            "provider": probe.provider,
            "model": probe.model,
            "fallback": probe.fallback,
            "answered_ms": probe.answered.as_ref().ok(),
        })).collect::<Vec<_>>()});
        let complete_rows = crate::doctor_report::lines(&data);
        assert!(
            complete_rows
                .iter()
                .any(|line| line.area == "lanes" && line.ok && !line.unread)
        );
        let rows: Vec<_> = crate::doctor_report::lines(&data)
            .into_iter()
            .filter(|line| line.area == "custody")
            .collect();
        assert_eq!(rows.len(), 1);
        let rendered = crate::doctor_report::render("fable", &rows).join("\n");
        let status = if OLD {
            assert!(rows[0].ok && !rows[0].unread);
            assert_eq!(transport.request_count(), 0);
            assert!(rendered.contains("read from the agent's vault"));
            "green-unchecked"
        } else {
            assert_eq!(transport.request_count(), 1);
            let request = transport.last_request().unwrap();
            assert_eq!(request.method, "GET");
            assert_eq!(request.url, "https://backup-fixture.invalid/models");
            assert!(request.header("authorization") == Some("Bearer fictional-backup"));
            assert_eq!(
                data["vault_provider_health"][PROVIDER]["token_differs"],
                true
            );
            match case {
                "accepted" => {
                    assert!(rows[0].ok && !rows[0].unread && rows[0].fix.is_none());
                    assert!(rendered.contains("listed models"));
                    assert_eq!(
                        data["vault_provider_health"][PROVIDER]["status"],
                        "verified"
                    );
                    "green-verified"
                }
                "refused" | "concurrent-reporting-write-isolation" => {
                    assert!(!rows[0].ok && rows[0].fix.is_some());
                    assert!(rendered.contains("refused") && rendered.contains("newer backup"));
                    assert_eq!(data["vault_provider_health"][PROVIDER]["status"], "refused");
                    "red-refused"
                }
                _ => {
                    assert!(rows[0].ok && rows[0].unread && rows[0].fix.is_some());
                    assert!(rendered.contains("inconclusive") && rendered.contains("retry"));
                    assert_eq!(
                        data["vault_provider_health"][PROVIDER]["status"],
                        "inconclusive"
                    );
                    "unproven-inconclusive"
                }
            }
        };
        assert_eq!(
            keychain.get("ouroboros-v2.fable", ITEM).unwrap().as_deref(),
            Some(LOCAL)
        );
        assert_eq!(
            vault.get_secret(ITEM, "apiKey").unwrap().as_deref(),
            Some(if concurrent { NEWER } else { BACKUP })
        );
        assert_eq!(saves.load(Ordering::SeqCst), 0);
        let auth_reader = CredentialManager::new("fable", redactor)
            .with_keychain(Arc::new(MemoryKeychain::new()))
            .with_provider_vault(Arc::new({
                let vault = vault.clone();
                move |provider| {
                    assert_eq!(provider, PROVIDER);
                    Ok(vault.get_secret(ITEM, "apiKey")?.map(Into::into))
                }
            }));
        let args = ["auth", "--provider", PROVIDER, "--check"].map(str::to_string);
        let parsed = crate::parse(&args).unwrap_or_else(|_| panic!("auth must parse"));
        let crate::ExecResult::Outcome { outcome, text } = crate::run_auth(
            &parsed,
            &auth_reader,
            &root,
            "fable",
            &mut std::io::Cursor::new([]),
        ) else {
            panic!("auth must return an outcome")
        };
        let auth_json = outcome.to_json();
        let auth_text = crate::render_outcome(&outcome, text, false).stdout;
        assert_eq!(auth_json["data"]["configured"], true);
        assert_eq!(auth_json["data"]["vault_configured"], true);
        assert_eq!(auth_json["data"]["source"], "vault");
        if OLD {
            assert_eq!(
                auth_json["postcondition"]["how"],
                "verified against live state"
            );
        } else {
            assert_eq!(auth_json["data"]["provider_tested"], false);
            assert!(auth_text.contains("provider not tested"));
            assert!(
                auth_json["postcondition"]["how"]
                    .as_str()
                    .unwrap()
                    .contains("provider not tested")
            );
        }
        for marker in ["fictional-local", "fictional-backup", "fictional-newer"] {
            assert!(!rendered.contains(marker) && !auth_json.to_string().contains(marker));
        }
        let receipt = json!({
            "tag": TAG,
            "release_commit": COMMIT,
            "compiled_commit": env!("OURO_BUILD_COMMIT"),
            "compiled_package_version": crate::cli_version(),
            "case": case,
            "custody_status": status,
            "custody_rendered": rendered,
            "backup_requests": transport.request_count(),
            "lane_answers": probes.iter().filter(|probe| probe.answered.is_ok()).count(),
            "lane_request_count": requests.len(),
            "local_store_unchanged": true,
            "backup_store_unchanged_by_reporter": true,
            "concurrent_writer_joined": concurrent,
            "reporter_saves": saves.load(Ordering::SeqCst),
            "auth_text": auth_text,
            "auth_summary": auth_json["summary"],
            "auth_postcondition": auth_json["postcondition"],
            "auth_provider_tested": auth_json["data"]["provider_tested"],
            "elapsed_ms": started.elapsed().as_millis(),
            "scope": "real release-source reporting code; in-memory stores and HTTP transport; no live service",
            "automatic_replacement_safety": "not exercised or authorized; hold unchanged",
        });
        assert_eq!(receipt["compiled_commit"], COMMIT);
        eprintln!("RECEIPT_3632 {receipt}");
        complete_rows
    }

    #[test]
    fn independent_3632_reporting_walk() {
        let mut reports = std::collections::BTreeMap::new();
        for (case, status, body) in [
            ("accepted", 200, r#"{"data":[{"id":"m1"}]}"#),
            ("refused", 401, "fictional refusal"),
            ("unavailable", 503, "fictional unavailable"),
            ("empty-listing", 200, r#"{"data":[]}"#),
            ("malformed-listing", 200, "not json"),
            ("policy-denied", 403, "policy denied"),
            ("rate-limited", 429, "rate limited"),
        ] {
            reports.insert(case, walk(case, Ok(FakeResponse::new(status, body)), false));
        }
        walk(
            "timeout",
            Err(TransportError::Timeout("fictional timeout".into())),
            false,
        );
        walk(
            "offline",
            Err(TransportError::Connect("fictional offline".into())),
            false,
        );
        let member = || crate::doctor_fleet::Member::for_self("fable", None, None, &[]);
        let refused = [(member(), reports.remove("refused").unwrap())];
        let (fresh, _) = crate::doctor_tell::news(&refused, &Default::default());
        if OLD {
            assert!(fresh.is_empty(), "old version did not notice the refusal");
        } else {
            assert_eq!(fresh.len(), 1);
            let told =
                std::collections::BTreeMap::from([(fresh[0].0.clone(), fresh[0].2.says.clone())]);
            let inconclusive = [(member(), reports.remove("unavailable").unwrap())];
            assert!(
                crate::doctor_tell::news(&inconclusive, &told).1.is_empty(),
                "inconclusive must not announce that the refusal cleared"
            );
            let accepted = [(member(), reports.remove("accepted").unwrap())];
            assert_eq!(
                crate::doctor_tell::news(&accepted, &told).1,
                [fresh[0].0.clone()]
            );
        }
        eprintln!(
            "RETENTION_3632 {}",
            json!({
                "tag": TAG,
                "refusal_detected": !fresh.is_empty(),
                "inconclusive_does_not_clear_refusal": if OLD { Value::Null } else { json!(true) },
                "accepted_clears_refusal": if OLD { Value::Null } else { json!(true) },
                "automatic_replacement_hold": "unchanged",
            })
        );
    }

    #[test]
    fn independent_3632_concurrent_reporting_is_not_a_save_safety_proof() {
        walk(
            "concurrent-reporting-write-isolation",
            Ok(FakeResponse::new(401, "fictional refusal")),
            true,
        );
    }
}
