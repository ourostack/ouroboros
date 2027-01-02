use ouro_core::{
    ContentBlock, Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
    offered_tools,
};
use ouro_hands::toolset::Hidden;
use serde_json::{Value, json};
use std::sync::Arc;

struct Catalog;

impl ToolExecutor for Catalog {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        [
            "mcp__west__reserve",
            "mcp__east__reserve",
            "mcp__desk-work__task_update",
            "mcp__desk__task_update",
            "mcp__other__task_update",
            "mcp__desk-work__task_focus",
            "mcp__desk__task_focus",
        ]
        .into_iter()
        .map(|name| {
            let job = if name.ends_with("__reserve") {
                "Reserve a conference room."
            } else {
                "Update the next step of a task they own."
            };
            ToolDescriptor::new(name, job, json!({"type":"object"}))
                .with_effect(Effect::Consequential, true)
        })
        .collect()
    }

    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        panic!("search must not execute a result")
    }
}

fn find(input: Value) -> ToolOutcome {
    find_in(Arc::new(Catalog), input)
}

fn find_in(tools: Arc<dyn ToolExecutor>, input: Value) -> ToolOutcome {
    Hidden::new(tools, None).execute(
        &ToolCall {
            id: "f".into(),
            name: "find_tools".into(),
            input,
        },
        &ToolContext {
            bundle_id: "synthetic".into(),
            session_id: "s".into(),
            trust: Trust::Own,
            subagent_depth: 0,
            approved: false,
            action_key: None,
            room_bytes: None,
        },
    )
}

#[test]
fn one_answer_for_a_tool_two_servers_have() {
    let out = find(json!({"need":"reserve"}));
    assert!(!out.is_error);
    assert_eq!(out.media.len(), 1);
    let phrased = find(json!({"need":"they want to reserve a conference room"}));
    assert_eq!(phrased.content, out.content);
    let exact = find(json!({"names":["mcp__west__reserve"]}));
    assert_eq!(
        exact.media,
        [ContentBlock::ToolReference {
            tool_name: "mcp__west__reserve".into()
        }]
    );
    let tools = offered_tools(&Hidden::new(Arc::new(Catalog), None), Trust::Own);
    let shown = |name: &str| tools.iter().find(|t| t.name == name).unwrap();
    assert!(shown("mcp__desk__task_update").defer_loading);
    assert!(shown("mcp__other__task_update").defer_loading);
    assert!(shown("mcp__east__reserve").confirm);
    assert_eq!(shown("mcp__east__reserve").effect, Effect::Consequential);
}

#[test]
fn an_unqualified_job_uses_the_primary_desk() {
    for name in ["task_focus", "task_update"] {
        let primary = format!("mcp__desk__{name}");
        let work = format!("mcp__desk-work__{name}");
        let matches = |input| {
            let result: Value = serde_json::from_str(&find(input).content).unwrap();
            result["matches"].clone()
        };
        let generic = matches(json!({"need":name}));
        assert_eq!(generic[0]["name"], primary);
        assert!(
            !generic
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["name"] == work)
        );
        assert_eq!(matches(json!({"names":[work]}))[0]["name"], work);
        if name == "task_update" {
            assert_eq!(
                matches(json!({"need":"update work on task"}))[0]["name"],
                primary
            );
        }
        assert_eq!(
            matches(json!({"need":format!("desk-work {name}")}))[0]["name"],
            work
        );
    }
}

/// A name as the list shows it finds its tool, one call for servers that share it.
#[test]
fn the_list_groups_names_by_server_and_each_one_is_found() {
    let tools = offered_tools(&Hidden::new(Arc::new(Catalog), None), Trust::Own);
    let list = &tools.last().unwrap().description;
    assert!(
        list.ends_with(
            "\ndesk, desk-work: task_focus task_update\neast, west: reserve\nother: task_update"
        ),
        "{list}"
    );
    let found = |input| {
        let reply: Value = serde_json::from_str(&find(input).content).unwrap();
        let matches = reply["matches"].as_array().unwrap().iter();
        matches
            .map(|m| m["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        found(json!({"names":["task_focus", "reserve"]})),
        ["mcp__desk__task_focus", "mcp__east__reserve"]
    );
    assert_eq!(
        found(json!({"names":["mcp__west__reserve", "task_focus"]})),
        ["mcp__west__reserve", "mcp__desk__task_focus"]
    );
}

/// A server with many tools is listed by the words in their names, without the verbs most share.
#[test]
fn a_big_server_is_listed_by_the_words_in_its_names() {
    struct Kitchen(usize);
    impl ToolExecutor for Kitchen {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            let odd = ["get_recipe", "add_recipe_note", "delete_tv-list"];
            let rest = (odd.len()..self.0).map(|n| format!("set_menu_{n}"));
            let names = odd.into_iter().map(str::to_owned).chain(rest);
            let named = names.map(|n| format!("mcp__kitchen__{n}"));
            named
                .map(|n| ToolDescriptor::new(n, "Cooking.", json!({"type":"object"})))
                .collect()
        }
        fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
            panic!("search must not execute a result")
        }
    }
    let list = |n| {
        let tools = offered_tools(&Hidden::new(Arc::new(Kitchen(n)), None), Trust::Own);
        tools.last().unwrap().description.clone()
    };
    let find = |need: &str| -> Value {
        let out = find_in(Arc::new(Kitchen(50)), json!({"need": need}));
        serde_json::from_str(&out.content).unwrap()
    };
    let (tv, menus) = (find("tv"), find("menu"));
    assert_eq!(tv["matches"][0]["name"], "mcp__kitchen__delete_tv-list");
    assert_eq!(tv["more"], Value::Null);
    assert_eq!(
        menus["more"],
        "39 fit as well as the last one; say more in need"
    );
    let big = list(50);
    assert!(
        big.ends_with(
            "\nkitchen (50 tools, names not shown; say what you need): about menu recipe note tv"
        ),
        "{big}"
    );
    assert!(list(49).contains("\nkitchen: add_recipe_note delete_tv-list get_recipe set_"));
}

#[test]
fn an_installed_connector_names_its_live_tools() {
    let out = find(json!({"need":"west"}));
    let reply: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(reply["matches"][0]["kind"], "connector");
    assert_eq!(reply["matches"][0]["configured"], true);
    assert_eq!(reply["matches"][1]["name"], "mcp__west__reserve");
}

#[test]
fn a_bad_query_says_how_to_try_again() {
    for input in [
        json!({}),
        json!({"names":[true]}),
        json!({"need":" "}),
        json!({"names":["missing"]}),
    ] {
        let out = find(input);
        assert!(out.is_error && out.content.contains("find_tools") && out.media.is_empty());
    }
}

#[test]
fn a_child_only_hears_about_skills_it_can_load() {
    use ouro_core::subagent::NarrowedTools;
    use ouro_hands::{CompositeTools, SkillTools, skills::SkillRegistry};

    let skills = Arc::new(SkillTools::new(Arc::new(
        SkillRegistry::builder().with_builtin().build().unwrap(),
    )));
    struct Read;
    impl ToolExecutor for Read {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            vec![ToolDescriptor::new("read_file", "Read a file", json!({}))]
        }
        fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
            panic!("search must not read a file")
        }
    }
    let base = Arc::new(CompositeTools::new(vec![Arc::new(Read), skills.clone()]));
    let ctx = ToolContext {
        bundle_id: "synthetic".into(),
        session_id: "child".into(),
        trust: Trust::Own,
        subagent_depth: 1,
        approved: false,
        action_key: None,
        room_bytes: None,
    };
    for allowed in [false, true] {
        let mut names = vec!["read_file".into()];
        if allowed {
            names.push("load_skill".into());
        }
        let child = Hidden::new(Arc::new(NarrowedTools::new(base.clone(), names)), Some(&[]))
            .with_skills(skills.clone());
        let tools = offered_tools(&child, ctx.trust);
        let search = tools.iter().find(|t| t.name == "find_tools").unwrap();
        assert!(search.description.contains("read_file"));
        assert_eq!(search.description.contains("load_skill"), allowed);
        let call = |name: &str, input| {
            child.execute(
                &ToolCall {
                    id: "query".into(),
                    name: name.into(),
                    input,
                },
                &ctx,
            )
        };
        let out = call("find_tools", json!({"names":["skill-management"]}));
        assert_eq!(out.is_error, !allowed, "{out:?}");
        assert_eq!(out.content.contains("load_skill"), allowed);
        assert_eq!(
            out.media.iter().any(
                |b| matches!(b,ContentBlock::ToolReference{tool_name} if tool_name=="load_skill")
            ),
            allowed
        );
        if allowed {
            let result = call("load_skill", json!({"name":"skill-management"}));
            assert!(!result.is_error && result.content.contains("# Skill: skill-management"));
        }
    }
}

struct Listed(Vec<ToolDescriptor>);

impl ToolExecutor for Listed {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.0.clone()
    }

    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        panic!("search must not execute a result")
    }
}

#[test]
fn every_name_asked_for_is_found_or_said_to_be_missing() {
    let mut names: Vec<_> = (0..10).map(|i| format!("queue_{i}")).collect();
    let tools = names
        .iter()
        .map(|n| ToolDescriptor::new(n, "Read a queue.", json!({})));
    let catalog = Hidden::new(Arc::new(Listed(tools.collect())), None);
    names.push("typo".into());
    let search = |input| {
        let call = ToolCall {
            id: "f".into(),
            name: "find_tools".into(),
            input,
        };
        let ctx = ToolContext {
            bundle_id: "synthetic".into(),
            session_id: "s".into(),
            trust: Trust::Own,
            subagent_depth: 0,
            approved: false,
            action_key: None,
            room_bytes: None,
        };
        let out = catalog.execute(&call, &ctx);
        let reply: Value = serde_json::from_str(&out.content).unwrap();
        (out.media.len(), reply["not_found"].clone())
    };
    assert_eq!(search(json!({"names":names})), (10, json!(["typo"])));
    assert_eq!(search(json!({"need":"queue"})), (8, Value::Null));
    let twice = find(json!({"names":["mcp__other__task_update", "task_update"]}));
    assert!(!twice.content.contains("not_found"), "{}", twice.content);
}

/// Its approval is answered by someone the tool accepts, and the call runs with their trust.
#[test]
fn a_friend_hears_of_a_family_only_tool_when_its_call_can_be_approved() {
    let tool = |name: &str, confirm| {
        let mut tool = ToolDescriptor::new(name, "Book a trip.", json!({}))
            .with_effect(Effect::Consequential, confirm);
        tool.family_requirement = ouro_core::FamilyRequirement::Always;
        tool
    };
    let catalog = Listed(vec![tool("asks", true), tool("refuses", false)]);
    let heard = |trust| {
        let tools = offered_tools(&catalog, trust);
        tools.into_iter().map(|t| t.name).collect::<Vec<_>>()
    };
    assert_eq!(heard(Trust::Friend), ["asks"]);
    assert_eq!(heard(Trust::Family), ["asks", "refuses"]);
}

/// It is given what it needs, so it reads nothing, and a search would name what it can't have.
#[test]
fn a_strangers_turn_holds_only_rest_and_the_call_it_may_be_handed() {
    let reads = ToolDescriptor::new("sense_status", "What the agent is doing.", json!({}));
    let calls = ToolDescriptor::new("voice_call", "Phone someone.", json!({}))
        .with_effect(Effect::Write, false)
        .checking_trust();
    let rest = ToolDescriptor::new("rest", "End the turn without a message.", json!({}));
    let tools = Hidden::new(Arc::new(Listed(vec![reads, calls, rest])), None);
    let held = offered_tools(&tools, Trust::Stranger);
    let names: Vec<_> = held.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["voice_call", "rest"]);
    assert!(
        held.iter().all(|t| !t.defer_loading),
        "nothing could load one"
    );
    assert_eq!(offered_tools(&tools, Trust::Acquaintance).len(), 4);
}
