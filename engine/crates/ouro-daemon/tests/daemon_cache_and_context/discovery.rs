use super::*;

// The first 25 pairs are v1's tool-catalog-finding cases in order. Each tool has a
// similarly named alternative: inspecting its permissions won't do the job.
fn jobs() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    include_str!("../discovery.tsv").lines().map(|line| {
        let (name, rest) = line.split_once('\t').unwrap();
        let (description, need) = rest.split_once('\t').unwrap();
        (name, description, need)
    })
}

struct Fictional(Vec<ToolDescriptor>);

impl Fictional {
    fn catalog() -> Self {
        let schema: Value = serde_json::from_str(include_str!("../discovery-input.json")).unwrap();
        Self(
            jobs()
                .flat_map(|(name, description, _)| {
                    [
                        ToolDescriptor::new(name, description, schema.clone()),
                        ToolDescriptor::new(
                            format!("{name}_permissions"),
                            "List access permissions for this operation.",
                            schema.clone(),
                        ),
                    ]
                })
                .collect(),
        )
    }
}

impl ToolExecutor for Fictional {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.0.clone()
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        if call.input["record"] != "sample" {
            return ToolOutcome::error("Supply the sample record.");
        }
        ToolOutcome::ok(format!("processed {} for sample", call.name))
    }
}

fn ask(id: &str, name: &str, input: Value) -> Result<ModelStream, ModelError> {
    stream(vec![
        Ok(ModelEvent::Block(ContentBlock::tool_use(id, name, input))),
        Ok(ModelEvent::Stop(StopReason::ToolUse)),
    ])
}

fn search(settings: Value, query: Value) -> (ModelRequest, Value) {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), settings);
    write(
        &root,
        "skills/garden/SKILL.md",
        "---\nname: garden\ndescription: Growing vegetables\n---\n## Winter pruning\nTrim after frost.",
    );
    let d = daemon(&root)
        .0
        .with_extra_tools(Arc::new(Fictional::catalog()));
    let model = Scripted::new(move |n, _| match n {
        0 => ask("f", "find_tools", query.clone()),
        _ => reply("finished", Usage::default()),
    });
    assert_completed(
        &d.run_turn(&turn("search", "find it", "first"), model.as_ref())
            .unwrap(),
    );
    let mut seen = model.requests(Call::Loop);
    let result = &seen[1].messages.last().unwrap().content[0];
    let ContentBlock::ToolResult {
        content,
        is_error: false,
        ..
    } = result
    else {
        panic!("{result:?}");
    };
    let matches = serde_json::from_str::<Value>(content).unwrap()["matches"].clone();
    (seen.remove(0), matches)
}

#[test]
fn only_the_front_tools_are_sent_in_full() {
    let (first, _) = search(json!({"desk":false}), json!({"need":"movie"}));
    let front: Vec<_> = first
        .tools
        .iter()
        .filter(|d| !d.defer_loading)
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(
        front,
        [
            "find_tools",
            "hand_off",
            "load_skill",
            "look_up",
            "peek_session",
            "read_file",
            "rest",
            "send_message",
            "shell",
            "web_search"
        ]
    );
    let (custom, _) = search(
        json!({"desk":false,"frontTools":["library_search"]}),
        json!({"need":"movie"}),
    );
    let names: Vec<_> = custom
        .tools
        .iter()
        .filter(|d| !d.defer_loading)
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(names, ["find_tools", "library_search", "rest"]);
}

/// With only its name in the list, a friend who asked for something their chat can't open was turned
/// away: the agent searched, found nothing, and never read what the tool is for.
#[test]
fn a_friends_chat_starts_with_the_way_to_get_what_it_cant_open() {
    for settings in [json!({"desk":false}), json!({"desk":false,"frontTools":[]})] {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(&bundle(dir.path(), settings)).0;
        for (trust, deferred) in [
            (Trust::Friend, false),
            (Trust::Acquaintance, false),
            (Trust::Family, true),
        ] {
            let model = Scripted::new(|_, _| reply("finished", Usage::default()));
            let key = trust.as_str();
            let mut req = turn(key, "send me the research", key);
            req.trust = trust;
            assert_completed(&d.run_turn(&req, model.as_ref()).unwrap());
            let seen = model.requests(Call::Loop);
            let tool = |name: &str| seen[0].tools.iter().find(|t| t.name == name).unwrap();
            assert_eq!(tool("family_request").defer_loading, deferred, "{trust:?}");
            let listed = tool("find_tools").description.contains("family_request");
            assert_eq!(listed, deferred, "{trust:?}");
        }
    }
}

#[test]
fn private_memory_tools_are_offered_and_found_only_where_they_open() {
    for settings in [json!({"desk":false}), json!({"desk":false,"frontTools":[]})] {
        let deferred = settings.get("frontTools").is_some();
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(&bundle(dir.path(), settings)).0;
        for trust in Trust::ALL.into_iter().filter(|t| *t > Trust::Stranger) {
            let model = Scripted::new(|n, _| match n {
                0 => ask(
                    "find",
                    "find_tools",
                    json!({"names":["look_up","arc_query","desk_search","list_skills"]}),
                ),
                _ => reply("finished", Usage::default()),
            });
            let key = trust.as_str();
            let mut req = turn(key, "find tools", key);
            req.trust = trust;
            assert_completed(&d.run_turn(&req, model.as_ref()).unwrap());
            let seen = model.requests(Call::Loop);
            let tools = &seen[0].tools;
            let find = tools.iter().find(|t| t.name == "find_tools").unwrap();
            let ContentBlock::ToolResult {
                content,
                media,
                is_error: false,
                ..
            } = &seen[1].messages.last().unwrap().content[0]
            else {
                panic!("expected a search result for {trust:?}");
            };
            let matches = serde_json::from_str::<Value>(content).unwrap();
            let found = |name: &str| {
                matches["matches"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| m["name"] == name)
            };
            assert!(found("list_skills"));
            let allowed = matches!(trust, Trust::Own | Trust::Family);
            for name in ["look_up", "arc_query", "desk_search"] {
                // A guest's turn looks up what was said in its own chat.
                let allowed = allowed || name == "look_up";
                let deferred = deferred || name != "look_up";
                let tool = tools.iter().find(|t| t.name == name);
                assert_eq!(tool.map(|t| t.defer_loading), allowed.then_some(deferred));
                assert_eq!(find.description.contains(name), allowed && deferred);
                assert_eq!(found(name), allowed);
                assert_eq!(
                    media.iter().any(|b| matches!(b, ContentBlock::ToolReference { tool_name } if tool_name == name)),
                    allowed && deferred
                );
            }
        }
    }
}

#[test]
fn hand_off_is_in_front_and_a_subagent_can_still_be_found() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), json!({"desk":false}));
    let d = daemon(&root).0;
    let model = Scripted::new(|n, _| match n {
        0 => ask("find", "find_tools", json!({"names":["subagent_spawn"]})),
        _ => reply("finished", Usage::default()),
    });
    assert_completed(
        &d.run_turn_arc(&turn("a", "hello", "one"), model.clone())
            .unwrap(),
    );
    let seen = model.requests(Call::Loop);
    let tools = &seen[0].tools;
    assert!(
        tools
            .iter()
            .any(|t| t.name == "hand_off" && !t.defer_loading)
    );
    assert!(
        tools
            .iter()
            .any(|t| t.name == "subagent_spawn" && t.defer_loading)
    );
    assert!(matches!(
        &seen[1].messages.last().unwrap().content[0],
        ContentBlock::ToolResult { is_error: false, media, .. }
            if matches!(media.as_slice(), [ContentBlock::ToolReference { tool_name }] if tool_name == "subagent_spawn")
    ));
}

#[test]
fn a_turn_without_hand_off_keeps_its_spawn_tool_in_front() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), json!({"desk":false}));
    let tools = ouro_mind::testing::RecordingTools::new(&["subagent_spawn"]);
    let d = daemon(&root).0.with_tools(Box::new(tools));
    let model = Scripted::new(|_, _| reply("finished", Usage::default()));
    assert_completed(
        &d.run_turn(&turn("a", "hello", "one"), model.as_ref())
            .unwrap(),
    );
    let seen = model.requests(Call::Loop);
    assert!(
        seen[0]
            .tools
            .iter()
            .any(|t| t.name == "subagent_spawn" && !t.defer_loading)
    );
}

#[test]
fn the_names_of_the_rest_are_in_find_tools() {
    let (first, matched) = search(
        json!({"desk":false}),
        json!({"names":["library_queue","library_queue"]}),
    );
    assert_eq!(matched.as_array().unwrap().len(), 1);
    assert_eq!(matched[0]["name"], "library_queue");
    let find = first.tools.iter().find(|d| d.name == "find_tools").unwrap();
    for tool in first.tools.iter().filter(|t| t.defer_loading) {
        assert!(find.description.contains(&tool.name), "{}", tool.name);
    }
}

#[test]
fn a_connector_that_isnt_set_up_says_what_it_needs() {
    let (_, matched) = search(json!({"desk":false}), json!({"need":"telegram"}));
    assert_eq!(matched[0]["kind"], "connector");
    assert!(matched[0]["setup"].as_str().unwrap().contains("BotFather"));
    assert!(
        matched[0]["setup"]
            .as_str()
            .unwrap()
            .contains("ouro connect telegram")
    );
    let (_, configured) = search(
        json!({"desk":false,"senses":{"telegram":{"enabled":true}}}),
        json!({"need":"telegram"}),
    );
    assert_eq!(configured[0]["configured"], true);
    assert!(configured[0].get("setup").is_none());
    let (_, legacy) = search(
        json!({"desk":false,"senses":{"imessage":false,"bluebubbles":{"enabled":true}}}),
        json!({"need":"imessage"}),
    );
    assert_eq!(legacy[0]["configured"], true);
    assert!(legacy[0].get("setup").is_none());
}

#[test]
fn skill_and_how_to_matches_say_what_to_load() {
    let (_, matched) = search(json!({"desk":false}), json!({"need":"winter pruning"}));
    assert_eq!(matched[0]["kind"], "skill");
    assert_eq!(matched[0]["name"], "garden");
    assert_eq!(matched[0]["section"], "Winter pruning");
    assert_eq!(matched[0]["tool"], "load_skill");
    let (_, instructions) = search(json!({"desk":false}), json!({"need":"frost"}));
    assert_eq!(instructions[0]["section"], "Winter pruning");
}

#[test]
fn a_replayed_schema_counts_against_the_window_but_an_unused_one_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(
        dir.path(),
        json!({"desk":false,"context":{"maxTokens":20_000}}),
    );
    let tool = ToolDescriptor::new(
        "library_queue",
        "Check progress.",
        json!({
            "type":"object", "description":"x".repeat(70_000),
        }),
    );
    let d = daemon(&root)
        .0
        .with_extra_tools(Arc::new(Fictional(vec![tool])));
    let earlier = Message::user_text("Keep the original question.");
    for session in ["unused", "referenced", "called", "orphan", "guest"] {
        let mut history = vec![earlier.clone()];
        if matches!(session, "referenced" | "orphan" | "guest") {
            history.push(Message::assistant(vec![ContentBlock::tool_use(
                "s",
                "find_tools",
                json!({"need":"progress"}),
            )]));
            history.push(Message::user(vec![ContentBlock::tool_result_with_media(
                "s",
                "found",
                false,
                vec![ContentBlock::ToolReference {
                    tool_name: "library_queue".into(),
                }],
            )]));
            if session == "orphan" {
                history[1].removed = Some("removed from chat".into());
            }
            if session == "guest" {
                history[0] = attach_turn_context(
                    &earlier,
                    "time_utc: 2025-12-31T09:00:00Z\nsense: cli\ntrust: Family",
                );
            }
        } else if session == "called" {
            history.push(Message::assistant(vec![ContentBlock::tool_use(
                "q",
                "library_queue",
                json!({"record":"sample"}),
            )]));
            history.push(Message::user(vec![ContentBlock::tool_result(
                "q", "ok", false,
            )]));
        }
        history.push(Message::assistant_text("Noted."));
        seed_history(&root, session, &history);
        let model = Scripted::new(|_, _| reply("Ready.", Usage::default()));
        let mut req = turn(session, "Next?", session);
        if session == "guest" {
            req.trust = Trust::Friend;
        }
        let report = d.run_turn(&req, model.as_ref()).unwrap();
        assert_completed(&report);
        let calls = model.requests(Call::Loop);
        let sent = &calls[0];
        assert!(
            sent.tools
                .iter()
                .any(|t| t.name == "library_queue" && t.defer_loading)
        );
        assert_eq!(report.trimmed_messages > 0, session == "called");
        if matches!(session, "orphan" | "guest") {
            assert_eq!(saved_history(&root, session)[2], history[2]);
        } else if session != "called" {
            assert_eq!(sent.messages[0].text(), earlier.text());
        }
        if session == "referenced" {
            assert!(matches!(&sent.messages[2].content[0],
                ContentBlock::ToolResult {content,media,..} if content == ouro_mind::context::OUTPUT_LEFT && media.is_empty()));
        }
        let wire = ouro_providers::responses::build_body(sent, None).unwrap();
        assert!(serde_json::to_vec(&wire).unwrap().len().div_ceil(4) < 20_000);
        let native = ouro_providers::anthropic::build_body(sent).unwrap();
        let library = native["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "library_queue")
            .unwrap();
        assert_eq!(library["defer_loading"], true);
    }
}

#[test]
fn a_later_search_still_pays_for_a_schema_after_its_older_call_leaves() {
    use ouro_mind::context::{
        estimate_sent_tokens, replayed_schema_tokens, trim_report_with_tools,
    };
    use ouro_providers::chat::{self, ChatOptions, MaxTokensField};
    let tools = [
        ToolDescriptor::new("find_tools", "Find", json!({})),
        ToolDescriptor::new(
            "library_queue",
            "Progress",
            json!({"description":"x".repeat(48_000)}),
        )
        .deferred(),
    ];
    let search = |id: &str| {
        [
            Message::assistant(vec![ContentBlock::tool_use(
                id,
                "find_tools",
                json!({"need":"progress"}),
            )]),
            Message::user(vec![ContentBlock::tool_result_with_media(
                id,
                "found",
                false,
                vec![ContentBlock::ToolReference {
                    tool_name: "library_queue".into(),
                }],
            )]),
        ]
    };
    let mut history = Vec::from(search("earlier"));
    history.push(Message::assistant(vec![ContentBlock::tool_use(
        "q",
        "library_queue",
        json!({}),
    )]));
    history.push(Message::user(vec![ContentBlock::tool_result(
        "q", "ok", false,
    )]));
    history.extend((0..6).map(|_| Message::user_text("y".repeat(4_000))));
    let keep = history.len();
    history.push(Message::user_text("Continue").with_id("turn:retry"));
    history.extend(search("now"));
    let budget = ouro_mind::ContextBudget::new(20_000, 50).with_fixed(5_000);
    let size = |chat: &[Message]| {
        budget.fixed_tokens + estimate_sent_tokens(chat) + replayed_schema_tokens(chat, &tools)
    };
    assert!(size(&history) > 35_000);
    // A retry protects the later search. On the following turn its short
    // result can make room, but only once the older call no longer needs it.
    for protected in [keep, history.len()] {
        let trim = trim_report_with_tools(
            &history,
            &history,
            &budget,
            size(&history),
            protected,
            protected,
            &tools,
        );
        let fixed = size(&history[protected..]);
        assert_eq!(trim.target_tokens, fixed + (20_000 - fixed) / 2);
        let mut kept = history.clone();
        trim.outputs.apply(&mut kept, 0, Path::new(""));
        kept.drain(..trim.messages_dropped);
        assert!(size(&kept) <= trim.target_tokens, "{trim:?}");
        assert!(kept.ends_with(&history[protected..]));
        if protected == history.len() {
            assert_eq!(trim.messages_dropped, 4, "keep all six later messages");
        }
        let mut req = ModelRequest::new("outward", "synthetic-1", kept);
        req.tools = tools.to_vec();
        let options = ChatOptions {
            max_tokens_field: MaxTokensField::MaxTokens,
            reasoning_effort: None,
            max_output_tokens_limit: None,
        };
        for wire in [
            ouro_providers::responses::build_body(&req, None).unwrap(),
            chat::build_body(&req, &options).unwrap(),
        ] {
            let wire = wire.to_string();
            assert_eq!(wire.contains("input schema:"), protected == keep);
            assert!(wire.len().div_ceil(4) + budget.fixed_tokens < 20_000);
        }
        let native = ouro_providers::anthropic::build_body(&req).unwrap();
        assert_eq!(
            native["messages"].to_string().contains("tool_reference"),
            protected == keep
        );
    }
}

#[test]
fn stop_trimming_between_siblings_when_the_listing_alone_makes_room() {
    use ouro_mind::context::{
        OUTPUT_LEFT, estimate_sent_tokens, replayed_schema_tokens, trim_report_with_tools,
    };
    use ouro_providers::chat::{self, ChatOptions, MaxTokensField};
    let tool = ToolDescriptor::new(
        "library_queue",
        "Progress",
        json!({"type":"object","description":"x".repeat(4_000)}),
    );
    let tools = [
        ToolDescriptor::new("find_tools", "Find", json!({})),
        tool.clone().deferred(),
    ];
    let call = |id, name| ContentBlock::tool_use(id, name, json!({}));
    let history = vec![
        Message::user_text("Keep my place."),
        Message::assistant(vec![
            call("receipt", "send_message"),
            call("listing", "read_file"),
            call("search", "find_tools"),
        ]),
        Message::user(vec![
            ContentBlock::tool_result("receipt", "sent".repeat(100), false),
            ContentBlock::tool_result("listing", "y".repeat(100_000), false),
            ContentBlock::tool_result_with_media(
                "search",
                "found",
                false,
                vec![ContentBlock::ToolReference {
                    tool_name: "library_queue".into(),
                }],
            ),
        ]),
        Message::assistant_text("Noted."),
    ];
    let budget = ouro_mind::ContextBudget::new(20_000, 50).with_fixed(5_000);
    let size = |chat: &[Message]| {
        budget.fixed_tokens + estimate_sent_tokens(chat) + replayed_schema_tokens(chat, &tools)
    };
    let trim = trim_report_with_tools(
        &history,
        &history,
        &budget,
        size(&history),
        history.len(),
        history.len(),
        &tools,
    );
    assert_eq!(trim.target_tokens, 12_500);
    assert_eq!((trim.outputs_dropped, trim.messages_dropped), (1, 0));
    let mut expected = history.clone();
    expected[2].content[1] = ContentBlock::tool_result("listing", OUTPUT_LEFT, false);
    assert!(size(&expected) <= trim.target_tokens);
    let mut kept = history.clone();
    trim.outputs.apply(&mut kept, 0, Path::new(""));
    assert_eq!(kept, expected);
    let protected =
        trim_report_with_tools(&history, &history, &budget, size(&history), 1, 1, &tools);
    assert_eq!(protected.outputs_dropped, 0);

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(
        dir.path(),
        json!({"desk":false,"context":{"maxTokens":20_000}}),
    );
    seed_history(&root, "siblings", &history);
    let d = daemon(&root)
        .0
        .with_extra_tools(Arc::new(Fictional(vec![tool])));
    let model = Scripted::new(|_, _| reply("Ready.", Usage::default()));
    let report = d
        .run_turn(&turn("siblings", "Next?", "now"), model.as_ref())
        .unwrap();
    assert_completed(&report);
    assert_eq!(report.trimmed_messages, 0);
    assert_eq!(saved_history(&root, "siblings")[..expected.len()], expected);
    let sent = &model.requests(Call::Loop)[0];
    assert_eq!(
        unmarked(&sent.messages[..expected.len()]),
        unmarked(&expected)
    );
    let options = ChatOptions {
        max_tokens_field: MaxTokensField::MaxTokens,
        reasoning_effort: None,
        max_output_tokens_limit: None,
    };
    for wire in [
        chat::build_body(sent, &options).unwrap(),
        ouro_providers::responses::build_body(sent, None).unwrap(),
    ] {
        let wire = wire.to_string();
        assert!(wire.contains("input schema:") && wire.contains(&"x".repeat(4_000)));
        assert!(!wire.contains(&"y".repeat(100_000)));
    }
    let native = ouro_providers::anthropic::build_body(sent).unwrap();
    assert!(native["messages"].to_string().contains("tool_reference"));
    assert!(
        native["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "library_queue"
                && t["defer_loading"] == true
                && t["input_schema"]["description"] == "x".repeat(4_000))
    );
}

#[test]
fn a_reused_call_id_only_charges_and_cuts_the_result_that_loaded_the_schema() {
    use ouro_mind::context::OUTPUT_LEFT;

    for overflow_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(
            dir.path(),
            json!({
                "desk":false, "context":{"maxTokens": if overflow_first { ROOMY } else { 20_000 }}
            }),
        );
        let tool = ToolDescriptor::new(
            "library_queue",
            "Progress",
            json!({"type":"object","description":"x".repeat(80_000)}),
        );
        let d = daemon(&root)
            .0
            .with_extra_tools(Arc::new(Fictional(vec![tool])));
        let call = |name| ContentBlock::tool_use("same", name, json!({}));
        let mut history = vec![
            Message::user_text("Keep these results."),
            Message::assistant(vec![call("read_file")]),
            Message::user(vec![ContentBlock::tool_result(
                "same",
                "earlier step",
                false,
            )]),
            Message::assistant(vec![
                call(if overflow_first {
                    "send_message"
                } else {
                    "read_file"
                }),
                call("find_tools"),
            ]),
            Message::user(vec![
                ContentBlock::tool_result("same", "ordinary sibling", false),
                ContentBlock::tool_result_with_media(
                    "same",
                    "found",
                    false,
                    vec![ContentBlock::ToolReference {
                        tool_name: "library_queue".into(),
                    }],
                ),
            ]),
        ];
        if !overflow_first {
            // Charging both siblings would wrongly leave this listing in the request.
            history.push(Message::assistant(vec![call("read_file")]));
            history.push(Message::user(vec![ContentBlock::tool_result(
                "same",
                "y".repeat(60_000),
                false,
            )]));
        }
        history.push(Message::assistant_text("Noted."));
        seed_history(&root, "reused", &history);
        let model = Scripted::new(move |n, _| {
            if overflow_first && n == 0 {
                return Err(overflow());
            }
            reply("Ready.", Usage::default())
        });
        let report = d
            .run_turn(&turn("reused", "Next?", "now"), model.as_ref())
            .unwrap();
        assert_completed(&report);
        assert_eq!(report.trimmed_messages, 0);
        let requests = model.requests(Call::Loop);
        assert_eq!(requests.len(), if overflow_first { 2 } else { 1 });
        let sent = requests.last().unwrap();
        let saved = saved_history(&root, "reused");
        history[4].content[1] = ContentBlock::tool_result("same", OUTPUT_LEFT, false);
        if !overflow_first {
            history[6].content[0] = ContentBlock::tool_result("same", OUTPUT_LEFT, false);
        }
        assert_eq!(
            unmarked(&sent.messages[..history.len()]),
            unmarked(&history)
        );
        assert_eq!(saved[..history.len()], history);
        let wire = ouro_providers::responses::build_body(sent, None)
            .unwrap()
            .to_string();
        assert!(wire.contains("ordinary sibling") && wire.contains("earlier step"));
        assert!(!wire.contains("input schema:"));
        let event = if overflow_first {
            "context_overflow_retry"
        } else {
            "context_trimmed"
        };
        assert_eq!(
            attr(&events(&d, event)[0], "outputs_dropped"),
            if overflow_first { 1 } else { 2 }
        );
    }
}

#[test]
fn a_short_inactive_reference_stays_when_a_later_listing_makes_room() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(
        dir.path(),
        json!({"desk":false,"context":{"maxTokens":20_000}}),
    );
    let d = daemon(&root).0;
    for name in ["read_file", "no_longer_present"] {
        let short = Message::user(vec![ContentBlock::tool_result_with_media(
            "s",
            "found",
            false,
            vec![ContentBlock::ToolReference {
                tool_name: name.into(),
            }],
        )]);
        let history = [
            Message::user_text("Earlier"),
            Message::assistant(vec![ContentBlock::tool_use("s", "find_tools", json!({}))]),
            short.clone(),
            Message::assistant(vec![ContentBlock::tool_use("q", "read_file", json!({}))]),
            Message::user(vec![ContentBlock::tool_result(
                "q",
                "x".repeat(100_000),
                false,
            )]),
            Message::assistant_text("Noted."),
        ];
        seed_history(&root, name, &history);
        let model = Scripted::new(|_, _| reply("Ready.", Usage::default()));
        let report = d
            .run_turn(&turn(name, "Next?", name), model.as_ref())
            .unwrap();
        assert_completed(&report);
        let saved = saved_history(&root, name);
        assert_eq!(saved[2], short);
        assert!(
            matches!(&saved[4].content[0],ContentBlock::ToolResult{content,..} if content == ouro_mind::context::OUTPUT_LEFT)
        );
    }
}

#[test]
fn existing_find_and_use_tools_keep_their_names_beside_a_compact_catalog() {
    use ouro_providers::{
        FakeResponse, FakeTransport, OpenAiCompatConfig, OpenAiCompatibleProvider,
        OpenAiResponsesProvider, ResponsesConfig,
    };
    for (responses, visible) in [(false, true), (true, true), (false, false), (true, false)] {
        let dir = tempfile::tempdir().unwrap();
        let names = ["find_tools", "find_tools_2", "use_tool", "use_tool_2"];
        let front = if visible { &names[..] } else { &[] };
        let root = bundle(dir.path(), json!({"desk":false, "frontTools":front}));
        let mut catalog = Fictional::catalog();
        catalog.0.extend(
            names.map(|name| ToolDescriptor::new(name, "Original tool", json!({"type":"object"}))),
        );
        let d = daemon(&root).0.with_extra_tools(Arc::new(catalog));
        let transport = Arc::new(FakeTransport::new());
        let invoke = |name: &'static str| {
            let input = json!({"record":"sample"});
            if front.contains(&name) {
                (name, input)
            } else {
                ("use_tool_3", json!({"name":name,"input":input}))
            }
        };
        let calls = [
            (
                "find_tools_3",
                json!({"names":["library_queue","find_tools","use_tool"]}),
            ),
            invoke("find_tools"),
            invoke("use_tool"),
            invoke("library_queue"),
        ];
        for (index, (name, args)) in calls.into_iter().enumerate() {
            let id = format!("c{index}");
            let arguments = args.to_string();
            let (event, end) = if responses {
                (
                    json!({"type":"response.output_item.done","item":{
                    "type":"function_call","call_id":id,"name":name,"arguments":arguments}}),
                    json!({"type":"response.completed","response":{}}),
                )
            } else {
                (
                    json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,
                    "function":{"name":name,"arguments":arguments}}]}}]}),
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                )
            };
            transport.push(FakeResponse::sse(&format!(
                "data: {event}\n\ndata: {end}\n\n"
            )));
        }
        let model: Box<dyn ModelExecutor> = if responses {
            transport.push(FakeResponse::sse("data: {\"type\":\"response.output_text.delta\",\"delta\":\"Finished.\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{}}\n\n"));
            Box::new(OpenAiResponsesProvider::new(
                ResponsesConfig::openai("test-key"),
                transport.clone(),
            ))
        } else {
            transport.push(FakeResponse::sse("data: {\"choices\":[{\"delta\":{\"content\":\"Finished.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"));
            Box::new(OpenAiCompatibleProvider::new(
                OpenAiCompatConfig::generic("compat", "https://compat.test/v1", "test-key"),
                transport.clone(),
            ))
        };
        assert_completed(
            &d.run_turn(
                &turn("collisions", "Check progress", "first"),
                model.as_ref(),
            )
            .unwrap(),
        );
        let requests = transport.requests();
        let opening = requests[0].body_json().unwrap();
        assert!(opening.to_string().len().div_ceil(4) < 30_000);
        let tools = opening["tools"].as_array().unwrap();
        let functions: Vec<_> = tools
            .iter()
            .map(|t| if responses { t } else { &t["function"] })
            .collect();
        for name in names {
            assert_eq!(
                functions
                    .iter()
                    .any(|f| f["name"] == name && f["description"] == "Original tool"),
                visible
            );
        }
        assert!(functions.iter().any(|f| f["name"] == "find_tools_3"
            && f["description"].as_str().unwrap().contains("library_queue")));
        assert!(functions.iter().any(|f| f["name"] == "use_tool_3"
            && f["description"].as_str().unwrap().contains("find_tools_3")));
        let last = requests.last().unwrap().body_json().unwrap();
        let history = last[if responses { "input" } else { "messages" }].to_string();
        assert!(history.contains("use_tool_3 name=library_queue, input schema:"));
        for name in ["find_tools", "use_tool", "library_queue"] {
            assert!(
                history.contains(&format!("processed {name} for sample")),
                "{name}"
            );
        }
        let report = ouro_daemon::nerves::surface_usage::usage_report(
            &d.arc_store().unwrap(),
            NEW_YEAR_MS,
            1,
            &[],
        )
        .unwrap();
        let usage = |name: &str| report.iter().find(|u| u.name == name).unwrap();
        assert_eq!(usage("library_queue").after_search, 1);
        assert_eq!(usage("find_tools").calls, 1);
        assert_eq!(usage("find_tools_3").calls, 1);
        assert_eq!(usage("find_tools").after_search, u64::from(!visible));
        assert_eq!(usage("use_tool").after_search, u64::from(!visible));
        assert_eq!(usage("find_tools").searches, 0);
        assert_eq!(usage("find_tools_3").searches, 1);
    }
}

#[test]
fn a_missing_portable_tool_returns_a_result_beside_a_successful_call() {
    use ouro_providers::{
        FakeResponse, FakeTransport, OpenAiCompatConfig, OpenAiCompatibleProvider,
        OpenAiResponsesProvider, ResponsesConfig,
    };
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(
        dir.path(),
        json!({"desk":false,
        "mcpServers":{"gone":{"command":dir.path().join("no-such-program")}}}),
    );
    let d = daemon(&root)
        .0
        .with_extra_tools(Arc::new(Fictional::catalog()));
    d.mcp_tools().ensure_connected();
    for responses in [false, true] {
        for trust in [Trust::Own, Trust::Friend] {
            let transport = Arc::new(FakeTransport::new());
            let calls = [("missing", "mcp__gone__echo"), ("valid", "library_queue")];
            let args = |name: &str| json!({"name":name,"input":{"record":"sample"}}).to_string();
            let model: Box<dyn ModelExecutor> = if responses {
                let mut sse = String::new();
                for (id, name) in calls {
                    let event = json!({"type":"response.output_item.done","item":{
                        "type":"function_call","call_id":id,"name":"use_tool","arguments":args(name)}});
                    sse.push_str(&format!("data: {event}\n\n"));
                }
                sse.push_str("data: {\"type\":\"response.completed\",\"response\":{}}\n\n");
                transport.push(FakeResponse::sse(&sse));
                transport.push(FakeResponse::sse("data: {\"type\":\"response.output_text.delta\",\"delta\":\"Finished.\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{}}\n\n"));
                Box::new(OpenAiResponsesProvider::new(
                    ResponsesConfig::openai("test-key"),
                    transport.clone(),
                ))
            } else {
                let calls: Vec<_> = calls.into_iter().enumerate().map(|(index,(id,name))| json!({
                    "index":index,"id":id,"function":{"name":"use_tool","arguments":args(name)}
                })).collect();
                let event = json!({"choices":[{"delta":{"tool_calls":calls}}]});
                transport.push(FakeResponse::sse(&format!("data: {event}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n")));
                transport.push(FakeResponse::sse("data: {\"choices\":[{\"delta\":{\"content\":\"Finished.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"));
                Box::new(OpenAiCompatibleProvider::new(
                    OpenAiCompatConfig::generic("compat", "https://compat.test/v1", "test-key"),
                    transport.clone(),
                ))
            };
            let key = format!("calls-{responses}-{}", trust.as_str());
            let mut req = turn(&key, "Check both", &key);
            req.trust = trust;
            let report = d.run_turn(&req, model.as_ref()).unwrap();
            assert_eq!(report.text, "Finished.");
            let requests = transport.requests();
            assert_eq!(requests.len(), 2);
            let wire = requests[1].body_json().unwrap();
            let results = &wire[if responses { "input" } else { "messages" }];
            let text = results.to_string();
            assert!(
                text.contains("processed library_queue for sample"),
                "{text}"
            );
            assert_eq!(
                text.contains("mcpServers.gone"),
                trust == Trust::Own,
                "{text}"
            );
            assert_eq!(
                text.contains("unknown tool `mcp__gone__echo`"),
                trust == Trust::Friend,
                "{text}"
            );
        }
    }
}

#[test]
fn a_parallel_call_cannot_have_used_its_siblings_search_result() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), json!({"desk":false}));
    let d = daemon(&root)
        .0
        .with_extra_tools(Arc::new(Fictional::catalog()));
    let model = Scripted::new(|n, _| match n {
        0 => stream(vec![
            Ok(ModelEvent::Block(ContentBlock::tool_use(
                "f",
                "find_tools",
                json!({"names":["library_queue"]}),
            ))),
            Ok(ModelEvent::Block(ContentBlock::tool_use(
                "q",
                "library_queue",
                json!({"record":"sample"}),
            ))),
            Ok(ModelEvent::Stop(StopReason::ToolUse)),
        ]),
        _ => reply("finished", Usage::default()),
    });
    assert_completed(
        &d.run_turn(&turn("a", "check progress", "one"), model.as_ref())
            .unwrap(),
    );
    let store = d.arc_store().unwrap();
    let report =
        ouro_daemon::nerves::surface_usage::usage_report(&store, NEW_YEAR_MS, 1, &[]).unwrap();
    let used = report.iter().find(|u| u.name == "library_queue").unwrap();
    assert_eq!((used.calls, used.after_search), (1, 0));
}

fn search_beside_skipped_rest() -> Result<ModelStream, ModelError> {
    stream(vec![
        Ok(ModelEvent::Block(ContentBlock::tool_use(
            "same",
            "rest",
            json!({"reason":"finished"}),
        ))),
        Ok(ModelEvent::Block(ContentBlock::tool_use(
            "same",
            "find_tools",
            json!({"names":["library_queue"]}),
        ))),
        Ok(ModelEvent::Block(ContentBlock::tool_use(
            "failed",
            "house_status",
            json!({}),
        ))),
        Ok(ModelEvent::Stop(StopReason::ToolUse)),
    ])
}

#[test]
fn a_skipped_rest_cannot_take_the_search_result_with_its_id() {
    let dir = tempfile::tempdir().unwrap();
    let d = daemon(&bundle(dir.path(), json!({"desk":false})))
        .0
        .with_extra_tools(Arc::new(Fictional::catalog()));
    let model = Scripted::new(|n, _| match n {
        0 => search_beside_skipped_rest(),
        1 | 2 => ask("same", "library_queue", json!({"record":"sample"})),
        _ => reply("finished", Usage::default()),
    });
    assert_completed(
        &d.run_turn(&turn("queue", "check progress", "first"), model.as_ref())
            .unwrap(),
    );
    let report = ouro_daemon::nerves::surface_usage::usage_report(
        &d.arc_store().unwrap(),
        NEW_YEAR_MS,
        1,
        &[],
    )
    .unwrap();
    let usage = |name: &str| report.iter().find(|row| row.name == name).unwrap();
    assert_eq!(usage("find_tools").calls, 1);
    assert_eq!(usage("house_status").errors, 1);
    let used = usage("library_queue");
    assert_eq!((used.calls, used.after_search), (2, 1));
}

#[test]
fn a_same_key_retry_counts_the_search_once_even_after_a_restart() {
    check_restarted_search(None);
    check_restarted_search(Some("house_status"));
    check_restarted_search(Some("rest"));
}

fn check_restarted_search(sibling: Option<&'static str>) {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), json!({"desk":false}));
    let open = || {
        daemon(&root)
            .0
            .with_extra_tools(Arc::new(Fictional::catalog()))
    };
    let req = turn("queue", "check progress", "first");
    let reused = sibling.is_some();
    let interrupted = Scripted::new(move |n, _| match (n, sibling) {
        (0, Some("rest")) => search_beside_skipped_rest(),
        (0, Some(read)) => stream(vec![
            Ok(ModelEvent::Block(ContentBlock::tool_use(
                "same",
                read,
                json!({"record":"sample"}),
            ))),
            Ok(ModelEvent::Block(ContentBlock::tool_use(
                "same",
                "find_tools",
                json!({"names":["library_queue"]}),
            ))),
            Ok(ModelEvent::Stop(StopReason::ToolUse)),
        ]),
        (0, None) => ask("find", "find_tools", json!({"names":["library_queue"]})),
        _ => Err(ModelError::Unavailable("synthetic outage".into())),
    });
    let err = open()
        .run_turn_unjournaled(&req, interrupted.as_ref(), CancelToken::new())
        .unwrap_err();
    assert!(err.to_string().contains("synthetic outage"));
    if sibling == Some("rest") {
        let saved = saved_history(&root, "queue");
        assert_eq!(ouro_core::turn::finished_reply(&saved), None);
        let sent = ouro_core::sendable_messages(&saved);
        let calls = sent.iter().find(|m| m.has_tool_use()).unwrap().tool_uses();
        let find = calls
            .iter()
            .find(|(_, name, _)| *name == "find_tools")
            .unwrap()
            .0;
        let rest = calls.iter().find(|(_, name, _)| *name == "rest").unwrap().0;
        assert_ne!(find, rest);
        let results = &sent.last().unwrap().content;
        assert!(
            matches!(&results[0], ContentBlock::ToolResult {tool_use_id, is_error:false, media, ..}
            if tool_use_id == find && !media.is_empty())
        );
        assert!(
            matches!(&results[2], ContentBlock::ToolResult {tool_use_id, is_error:true, content, ..}
            if tool_use_id == rest && content.contains("Call rest again"))
        );
    }
    let d = open();
    let run = |req: &TurnRequest| {
        let model = Scripted::new(move |n, _| match (reused, n) {
            // A successful read with the same id must not make the failed use
            // count as a success and consume the match.
            (true, 0) => stream(vec![
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    "same",
                    "house_status",
                    json!({"record":"sample"}),
                ))),
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    "same",
                    "library_queue",
                    json!({}),
                ))),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ]),
            (false, 0) | (true, 1) => ask("use", "library_queue", json!({"record":"sample"})),
            (false, 1) | (true, 2) => ask("repeat", "library_queue", json!({"record":"sample"})),
            _ => reply("finished", Usage::default()),
        });
        assert_completed(
            &d.run_turn_unjournaled(req, model.as_ref(), CancelToken::new())
                .unwrap(),
        );
        let report = ouro_daemon::nerves::surface_usage::usage_report(
            &d.arc_store().unwrap(),
            NEW_YEAR_MS,
            1,
            &[],
        )
        .unwrap();
        let usage = |name: &str| report.iter().find(|row| row.name == name).unwrap();
        assert_eq!(usage("find_tools").calls, 1);
        let used = usage("library_queue");
        (used.calls, used.errors, used.after_search)
    };
    let failures = u64::from(reused);
    assert_eq!(
        run(&turn("queue", "another request", "other")),
        (2 + failures, failures, 0)
    );
    assert_eq!(run(&req), (4 + 2 * failures, 2 * failures, 1));
}

#[test]
fn an_approved_result_counts_even_when_another_daemon_resumes_it() {
    for (before, after) in [(false, false), (false, true), (true, false), (true, true)] {
        check_approved_search(before, after);
    }
}

fn check_approved_search(before: bool, after: bool) {
    use ouro_core::policy::ApprovalAnswer;
    use ouro_mind::context::replayed_schema_tokens;
    use ouro_providers::chat::{self, ChatOptions, MaxTokensField};
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), json!({"desk":false}));
    let open = |collision: bool| {
        let mut tools = Fictional::catalog();
        if collision {
            tools.0.push(ToolDescriptor::new(
                "find_tools",
                "Installed tool",
                json!({"type":"object","description":"x".repeat(80_000)}),
            ));
        }
        let reserve = tools
            .0
            .iter_mut()
            .find(|d| d.name == "flight_book")
            .unwrap();
        reserve.confirm = true;
        reserve.effect = ouro_core::Effect::Consequential;
        daemon(&root).0.with_extra_tools(Arc::new(tools))
    };
    let d = open(before);
    let search = if before { "find_tools_2" } else { "find_tools" };
    let model = Scripted::new(move |n, _| match n {
        0 => ask("f", search, json!({"names":["flight_book"]})),
        1 => stream(vec![
            Ok(ModelEvent::TextDelta("The offer".into())),
            Ok(ModelEvent::Stop(StopReason::MaxTokens)),
        ]),
        2 if before => ask("installed", "find_tools", json!({"record":"sample"})),
        step if step == 2 + usize::from(before) => {
            ask("run", "flight_book", json!({"record":"sample"}))
        }
        _ => reply("finished", Usage::default()),
    });
    let request = turn("trip", "book", "one");
    let paused = d.run_turn(&request, model.as_ref()).unwrap();
    assert_eq!(paused.status, "awaiting_approval");
    let store = d.arc_store().unwrap();
    let cp = store.list_session_approvals("trip").unwrap().remove(0);
    assert_eq!(cp.tool_call.name, "flight_book");
    let searches = |history: &[Message]| {
        history
            .iter()
            .flat_map(|m| &m.content)
            .filter(|b| {
                matches!(
                    b,
                    ContentBlock::ToolResult {
                        tool_search: true,
                        ..
                    }
                )
            })
            .count()
    };
    let saved = saved_history(&root, "trip");
    assert_eq!(searches(&saved), 1);
    drop(d);
    let answer = ApprovalAnswer {
        checkpoint_id: cp.id,
        digest: cp.digest,
        approved: true,
        actor_trust: Trust::Family,
    };
    assert_completed(
        &open(after)
            .resume(&request, &answer, model.as_ref())
            .unwrap(),
    );
    let calls = model.requests(Call::Loop);
    let resumed = calls.last().unwrap();
    assert_eq!(searches(&resumed.messages), 0);
    let current = resumed.tools.iter().find(|t| t.is_tool_search).unwrap();
    assert_eq!(
        current.name,
        if after { "find_tools_2" } else { "find_tools" }
    );
    assert_eq!(
        resumed
            .tools
            .iter()
            .any(|t| t.name == "find_tools" && t.defer_loading),
        after
    );
    let mut without = resumed.tools.clone();
    without.retain(|t| t.is_tool_search || t.name != "find_tools");
    for history in [&saved, &resumed.messages] {
        let extra = replayed_schema_tokens(history, &resumed.tools)
            - replayed_schema_tokens(history, &without);
        if before && after {
            assert!(extra >= 20_000);
        } else {
            assert_eq!(extra, 0);
        }
    }
    let options = ChatOptions {
        max_tokens_field: MaxTokensField::MaxTokens,
        reasoning_effort: None,
        max_output_tokens_limit: None,
    };
    let mut replay = resumed.clone();
    replay.messages = saved;
    let stored = saved_history(&root, "trip");
    assert_eq!(searches(&stored), 1);
    assert!(
        stored
            .iter()
            .flat_map(Message::tool_uses)
            .any(|(id, name, _)| id == "f" && name == search)
    );
    for request in [&replay, resumed] {
        let native = ouro_providers::anthropic::build_body(request).unwrap();
        let blocks = native["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().unwrap());
        let call = |id: &str| {
            blocks
                .clone()
                .find(|b| b["type"] == "tool_use" && b["id"] == id)
                .unwrap()
        };
        assert_eq!(call("f")["name"], current.name);
        if after {
            let descriptor = native["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == "find_tools")
                .unwrap();
            assert_eq!(descriptor["defer_loading"] == true, !before);
        }
        if before {
            assert_eq!(call("installed")["name"], "find_tools");
        }
        for (body, responses) in [
            (
                ouro_providers::responses::build_body(request, None).unwrap(),
                true,
            ),
            (chat::build_body(request, &options).unwrap(), false),
        ] {
            assert!(!body.to_string().contains("\"tool_search\""));
            let items = body[if responses { "input" } else { "messages" }]
                .as_array()
                .unwrap();
            let tool = |id: &str| {
                if responses {
                    items
                        .iter()
                        .find(|item| item["type"] == "function_call" && item["call_id"] == id)
                        .unwrap()
                } else {
                    let entry = items
                        .iter()
                        .flat_map(|item| item["tool_calls"].as_array().into_iter().flatten())
                        .find(|item| item["id"] == id)
                        .unwrap();
                    &entry["function"]
                }
            };
            assert_eq!(tool("f")["name"], current.name);
            if before {
                let actual = tool("installed");
                if after {
                    assert_eq!(actual["name"], "use_tool");
                    let args: Value =
                        serde_json::from_str(actual["arguments"].as_str().unwrap()).unwrap();
                    assert_eq!(args["name"], "find_tools");
                    assert_eq!(args["input"]["record"], "sample");
                } else {
                    assert_eq!(actual["name"], "find_tools");
                }
                assert!(body.to_string().contains("processed find_tools for sample"));
            }
        }
    }
    let report =
        ouro_daemon::nerves::surface_usage::usage_report(&store, NEW_YEAR_MS, 1, &[]).unwrap();
    assert_eq!(report.iter().map(|row| row.searches).sum::<u64>(), 1);
    assert_eq!(
        report.iter().find(|u| u.name == search).unwrap().searches,
        1
    );
    if before {
        let installed = report.iter().find(|u| u.name == "find_tools").unwrap();
        assert_eq!((installed.calls, installed.searches), (1, 0));
    }
    let used = report.iter().find(|u| u.name == "flight_book").unwrap();
    assert_eq!((used.calls, used.after_search), (1, 1));
}

#[test]
fn a_found_tool_can_be_called_in_the_next_step() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), json!({"desk":false}));
    let d = daemon(&root)
        .0
        .with_extra_tools(Arc::new(Fictional::catalog()));
    let model = Scripted::new(|n, req| match n {
        0 => ask("find", "find_tools", json!({"names":["library_queue"]})),
        1 | 3 => {
            if n == 3 {
                assert_eq!(req.messages.len(), 1);
            }
            ask("queue", "library_queue", json!({"record":"sample"}))
        }
        _ => {
            assert!(matches!(&req.messages.last().unwrap().content[0],
                ContentBlock::ToolResult { content, is_error: false, .. } if content == "processed library_queue for sample"));
            reply("finished", Usage::default())
        }
    });
    assert_completed(
        &d.run_turn(&turn("a", "check progress", "one"), model.as_ref())
            .unwrap(),
    );
    let mut later = turn("a", "check again", "two");
    later.clean_context = true;
    assert_completed(&d.run_turn(&later, model.as_ref()).unwrap());
    let store = d.arc_store().unwrap();
    let report =
        ouro_daemon::nerves::surface_usage::usage_report(&store, NEW_YEAR_MS, 1, &[]).unwrap();
    let used = |name: &str| {
        report
            .iter()
            .find(|u| u.kind == "tool" && u.name == name)
            .unwrap()
    };
    assert_eq!(used("find_tools").calls, 1);
    assert_eq!(
        (
            used("library_queue").calls,
            used("library_queue").after_search
        ),
        (2, 1)
    );
}

// A scripted caller measures reachability and execution, not model judgment. It may
// select the expected tool only if it was offered, directly or by a search for the job.
#[test]
fn a_hundred_jobs_reach_the_same_tools_under_thirty_thousand_initial_tokens() {
    use std::io::Write;

    assert_eq!(jobs().count(), 100);
    let mut counts = Vec::new();
    for compact in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = json!({"desk":false});
        if !compact {
            let root = bundle(dir.path(), settings.clone());
            let native = daemon(&root).0.tool_descriptors().unwrap();
            let all: Vec<_> = native
                .into_iter()
                .chain(Fictional::catalog().0)
                .map(|d| d.name)
                .chain(["chat_history".to_owned(), "set_effort".to_owned()])
                .collect();
            settings["frontTools"] = json!(all);
        }
        let root = bundle(dir.path(), settings);
        let d = daemon(&root)
            .0
            .with_extra_tools(Arc::new(Fictional::catalog()));
        let mut completed = 0;
        let mut largest = 0;
        let mut largest_wire = 0;
        for (index, (name, _, need)) in jobs().enumerate() {
            let model = Scripted::new(move |n, req| {
                if n == 0 && compact {
                    assert!(
                        req.tools
                            .iter()
                            .any(|t| t.name == "find_tools" && !t.defer_loading)
                    );
                    return ask("search", "find_tools", json!({"need":need}));
                }
                if n == usize::from(compact) {
                    if compact {
                        let ContentBlock::ToolResult {
                            content,
                            media,
                            is_error: false,
                            ..
                        } = &req.messages.last().unwrap().content[0]
                        else {
                            return reply("search failed", Usage::default());
                        };
                        let result: Value = serde_json::from_str(content).unwrap();
                        let found = result["matches"].as_array().unwrap();
                        assert!(found.len() <= 8);
                        if !found
                            .iter()
                            .take(if index < 50 { 5 } else { 8 })
                            .any(|t| t["kind"] == "tool" && t["name"] == name)
                            || !media.iter().any(|m| matches!(m, ContentBlock::ToolReference {tool_name} if tool_name == name))
                        {
                            return reply("not found", Usage::default());
                        }
                    } else if !req.tools.iter().any(|t| t.name == name && !t.defer_loading) {
                        return reply("not offered", Usage::default());
                    }
                    return ask("run", name, json!({"record":"sample"}));
                }
                reply("finished", Usage::default())
            });
            let key = format!("job-{index}");
            assert_completed(&d.run_turn(&turn(&key, need, &key), model.as_ref()).unwrap());
            let seen = model.requests(Call::Loop);
            let first = &seen[0];
            // Exclude the new search itself from the pre-change estimate.
            let visible: Vec<_> = first
                .tools
                .iter()
                .filter(|t| !t.defer_loading && (compact || t.name != "find_tools"))
                .collect();
            assert!(compact || first.tools.iter().all(|t| !t.defer_loading));
            let tokens = first
                .system
                .iter()
                .map(|b| b.text.len())
                .sum::<usize>()
                .div_ceil(4)
                + serde_json::to_vec(&visible).unwrap().len().div_ceil(4)
                + ouro_core::estimate_tokens(&first.messages);
            largest = largest.max(tokens);
            // Include the portable call wrapper and the entire serialized opening,
            // not just the descriptor list. No request leaves this process.
            let mut opening = first.clone();
            if !compact {
                opening.tools.retain(|t| t.name != "find_tools");
            }
            let wire = ouro_providers::responses::build_body(&opening, None).unwrap();
            largest_wire = largest_wire.max(serde_json::to_vec(&wire).unwrap().len());
            if seen.last().unwrap().messages.last().unwrap().content.iter().any(|b| matches!(b,
                ContentBlock::ToolResult { content, is_error:false, .. } if content == &format!("processed {name} for sample")
            )) {
                completed += 1;
            } else {
                eprintln!("missed {need}: expected {name}");
            }
        }
        // Keep the measured sizes in passing CI logs, without logging a prompt.
        let arm = if compact { "discovery" } else { "full" };
        writeln!(
            std::io::stdout().lock(),
            "Synthetic daemon {arm}: {completed}/100 jobs; largest opening: {largest} estimated tokens; largest Responses request: {largest_wire} bytes ({} estimated tokens at four bytes/token).",
            largest_wire.div_ceil(4)
        )
        .unwrap();
        if compact {
            assert!(largest_wire.div_ceil(4) < 30_000);
        }
        counts.push((completed, largest));
    }
    assert_eq!(counts[0].0, 100);
    assert!(counts[1].0 >= counts[0].0 && counts[1].1 < 30_000);
}

/// 250 tools as an agent with many connectors has them: two servers share the same ones.
fn an_agent_with_250_tools(dir: &Path) -> Daemon {
    let root = bundle(dir, json!({"desk":false}));
    let native = daemon(&root).0.tool_descriptors().unwrap().len();
    let servers = [
        "library",
        "library_archive",
        "travel",
        "house",
        "garden",
        "studio",
    ];
    let per_server = (250 - native).div_ceil(servers.len());
    let all: Vec<_> = jobs().collect();
    let tools = servers.iter().enumerate().flat_map(|(i, server)| {
        let first = i.saturating_sub(1) * per_server;
        let all = &all;
        (first..first + per_server).map(move |n| {
            let (name, about, _) = all[n % all.len()];
            let name = format!("mcp__{server}__{name}");
            ToolDescriptor::new(name, about, json!({"type":"object"}))
        })
    });
    let tools = Fictional(tools.collect());
    daemon(&root).0.with_extra_tools(Arc::new(tools))
}

// 8.9k: Slugger, 2027-01-01, what the instructions and the short tools need plus about 10 percent.
// claude-opus-5.6 counted 8,062 that day, and this test's estimate was 8,108. Fairly sure: it
// leaves the agent over half of the 20,000 its whole opening may take.
const ENGINE_TOKENS_LIMIT: u64 = 8_900;
/// What claude-opus-5.6 counts for having any tools at all, on 2026-12-31.
const TOOLS_AT_ALL: u64 = 285;

#[test]
fn the_engines_share_of_an_opening_stays_under_its_limit() {
    use ouro_daemon::nerves::opening::{prose_tokens, tool_tokens};
    let dir = tempfile::tempdir().unwrap();
    let d = an_agent_with_250_tools(dir.path());
    let model = Scripted::new(|_, _| reply("finished", Usage::default()));
    assert_completed(
        &d.run_turn(&turn("a", "hello", "one"), model.as_ref())
            .unwrap(),
    );
    let first = model.requests(Call::Loop).remove(0);
    assert!(first.tools.len() >= 250, "{}", first.tools.len());
    let text: usize = d
        .prompt_sections(Trust::Family)
        .into_iter()
        .filter(|(name, _)| matches!(name.as_str(), "instructions" | "turn-context"))
        .map(|(_, bytes)| bytes)
        .sum();
    let mut parts = vec![("engine text".to_owned(), prose_tokens(text) as u64)];
    let loaded = first.tools.iter().filter(|t| !t.defer_loading);
    parts.extend(loaded.map(|t| (t.name.clone(), tool_tokens(t) as u64)));
    let total = TOOLS_AT_ALL + parts.iter().map(|p| p.1).sum::<u64>();
    assert!(
        total < ENGINE_TOKENS_LIMIT,
        "Every agent pays the engine's {total} tokens before a person's first word. Say it in \
         fewer words, or leave a tool to be found: {parts:?}"
    );
}

#[test]
fn a_chats_opening_is_counted_by_part_as_the_provider_counted_it() {
    use ouro_daemon::nerves::opening::{Kind, Opening};
    let dir = tempfile::tempdir().unwrap();
    let d = an_agent_with_250_tools(dir.path());
    let counted = |input| Scripted::new(move |_, _| reply("finished", usage(input, 1, 0, 0)));
    let root = dir.path().join("synthetic.ouro");
    assert_completed(
        &d.run_turn(&turn("a", "hi", "one"), counted(9_000).as_ref())
            .unwrap(),
    );
    let opening = Opening::read(&root).unwrap();
    assert_eq!(opening.model, "synthetic-1");
    // All but the person's two letters.
    assert!((8_900..=9_010).contains(&opening.total()), "{opening:?}");
    let of = |kind| opening.parts.iter().filter(move |p| p.kind == kind);
    let soul = of(Kind::Own).next().unwrap();
    assert_eq!(soul.name, "psyche/SOUL.md");
    assert!(soul.tokens > 0);
    assert!(of(Kind::Tools).any(|p| p.name == "find_tools"));
    assert!(
        !of(Kind::Tools).any(|p| p.name.starts_with("mcp__")),
        "none of these is loaded"
    );
    assert!(!opening.own_front);

    // Nobody's chat: a guest gets a different one, and a clean turn carries no history.
    let mut guest = turn("b", "hi", "two");
    guest.trust = Trust::Friend;
    let mut clean = turn("c", "hi", "three");
    clean.clean_context = true;
    for req in [guest, clean] {
        assert_completed(&d.run_turn(&req, counted(50_000).as_ref()).unwrap());
    }
    assert_eq!(Opening::read(&root).as_ref(), Some(&opening));

    // A long chat's count is mostly its history's, so it keeps the short one's scale.
    let long = "x".repeat(400_000);
    let run = |id: &str, model: &Arc<Scripted>| {
        assert_completed(&d.run_turn(&turn(id, &long, id), model.as_ref()).unwrap());
        Opening::read(&root).unwrap()
    };
    let after = run("d", &counted(150_000));
    assert_eq!(after.scale, opening.scale);
    assert!(after.total().abs_diff(opening.total()) < 50, "{after:?}");

    // With no short chat counted, the parts are estimates and say so.
    std::fs::remove_file(root.join("state/opening.json")).unwrap();
    assert_eq!(run("e", &counted(150_000)).scale, None);
}
