//! `ouro-v2 models`: what this agent's own credential can use and what is newer than its lanes;
//! `--use <model>` moves lanes onto one after it answers a test request on each.

use crate::ax::{AxRef, OutcomeBuilder, Postcondition};
use crate::backup_cli::reply;
use crate::{ExecResult, Parsed, TOOL_NAME, failure, flag, live_client_for, next_step};
use ouro_daemon::Daemon;
use ouro_daemon::models::{self, Newer, Switch, SwitchError};
use ouro_daemon::providers::ProviderOffer;
use ouro_mind::{AgentConfig, LaneName};
use ouro_providers::{FieldSource, ModelInfo};
use serde_json::{Value, json};

const LANES: [LaneName; 2] = [LaneName::Outward, LaneName::Inner];

pub(crate) fn run(p: &Parsed, daemon: &Daemon) -> ExecResult {
    match flag(p, "use") {
        Some(model) => switch(p, daemon, model.trim()),
        None => list(daemon),
    }
}

fn list(daemon: &Daemon) -> ExecResult {
    let root = daemon.bundle().root();
    let agent = &daemon.bundle().agent;
    let polled = daemon.provider_offers();
    let offers: Vec<ProviderOffer> = polled
        .iter()
        .filter_map(|(_, r)| r.as_ref().ok().cloned())
        .collect();
    let failed: Vec<(&str, &str)> = polled
        .iter()
        .filter_map(|(p, r)| r.as_ref().err().map(|e| (p.as_str(), e.as_str())))
        .collect();
    if offers.is_empty() {
        let (problem, fix) = match failed.first() {
            Some((provider, why)) => (
                format!("could not read the models `{provider}` offers: {why}"),
                format!(
                    "store the credential with `{TOOL_NAME} auth --bundle {} --provider {provider} --credential-stdin` or check the provider's status, then run `{TOOL_NAME} models` again",
                    root.display()
                ),
            ),
            None => (
                "no lane names a provider that lists its models".to_string(),
                "set a lane's provider and model in agent.json, then run `ouro-v2 models` again"
                    .to_string(),
            ),
        };
        return reply(
            failure("models", "models_unavailable", problem, fix),
            String::new(),
        );
    }
    let newer = models::newer_models(agent, &offers);
    let headline = headline(agent, &newer);
    let mut lines = vec![headline.clone()];
    for offer in &offers {
        lines.push(format!(
            "{} lists {} model(s) for this agent's credential ({}):",
            offer.provider,
            offer.models.len(),
            offer.url
        ));
        for info in &offer.models {
            let tags = tags(agent, &offer.provider, info, &newer);
            let tags = if tags.is_empty() {
                String::new()
            } else {
                format!("  [{}]", tags.join("; "))
            };
            lines.push(format!("  {}  {}{tags}", info.id, describe(info)));
        }
    }
    for (provider, why) in &failed {
        lines.push(format!("{provider}: could not list its models: {why}"));
    }
    let mut out = OutcomeBuilder::done("models", &headline);
    out.target = Some(AxRef {
        kind: "agent".into(),
        id: agent.name.clone(),
        name: None,
    });
    out.findings = !newer.is_empty();
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "asked each lane provider's live /models with this agent's own stored credential"
            .into(),
    };
    out.data = Some(json!({
        "lanes": lanes_json(agent),
        "newer": newer.iter().map(newer_json).collect::<Vec<_>>(),
        "providers": offers.iter().map(|o| json!({
            "provider": o.provider,
            "url": o.url,
            "models": o.models.iter().map(|m| model_json(agent, &o.provider, m, &newer)).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "unavailable": failed.iter().map(|(p, why)| json!({"provider": p, "error": why})).collect::<Vec<_>>(),
    }));
    out.next = match newer.first() {
        Some(n) => vec![next_step(
            format!(
                "{TOOL_NAME} models --bundle {} --use {}",
                root.display(),
                n.model
            ),
            format!(
                "test {} on {} and move {} onto it if it answers",
                n.model,
                n.provider,
                lane_names(n.lanes.iter().map(|(l, _)| *l))
            ),
        )],
        None => Vec::new(),
    };
    ExecResult::Outcome {
        outcome: Box::new(out),
        text: lines.join("\n"),
    }
}

fn headline(agent: &AgentConfig, newer: &[Newer]) -> String {
    if newer.is_empty() {
        return format!(
            "Nothing newer than {}'s lanes ({}).",
            agent.name,
            current_lanes(agent)
        );
    }
    let named: Vec<String> = newer
        .iter()
        .map(|n| {
            let on: Vec<String> = n
                .lanes
                .iter()
                .map(|(l, m)| format!("{} on {m}", l.as_str()))
                .collect();
            format!("{}/{} ({})", n.provider, n.model, on.join(", "))
        })
        .collect();
    format!(
        "{} newer than {}'s lanes: {}",
        if newer.len() == 1 {
            "1 model".to_string()
        } else {
            format!("{} models", newer.len())
        },
        agent.name,
        named.join("; ")
    )
}

fn current_lanes(agent: &AgentConfig) -> String {
    LANES
        .iter()
        .map(|&l| {
            let lane = agent.lane(l);
            format!(
                "{} on {}/{}",
                l.as_str(),
                lane.provider.as_deref().unwrap_or("-"),
                lane.model.as_deref().unwrap_or("-")
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn lanes_on(agent: &AgentConfig, provider: &str, model: &str) -> Vec<LaneName> {
    LANES
        .into_iter()
        .filter(|&l| {
            let lane = agent.lane(l);
            lane.provider.as_deref() == Some(provider)
                && lane
                    .model
                    .as_deref()
                    .is_some_and(|m| models::same_model(m, model))
        })
        .collect()
}

fn newer_for(newer: &[Newer], provider: &str, model: &str) -> Vec<LaneName> {
    newer
        .iter()
        .filter(|n| n.provider == provider && n.model == model)
        .flat_map(|n| n.lanes.iter().map(|(l, _)| *l))
        .collect()
}

fn tags(agent: &AgentConfig, provider: &str, info: &ModelInfo, newer: &[Newer]) -> Vec<String> {
    let mut tags = Vec::new();
    let on = lanes_on(agent, provider, &info.id);
    if !on.is_empty() {
        tags.push(format!("{} on it", lane_names(on)));
    }
    let ahead = newer_for(newer, provider, &info.id);
    if !ahead.is_empty() {
        tags.push(format!("newer than {}", lane_names(ahead)));
    }
    tags
}

fn lane_names(lanes: impl IntoIterator<Item = LaneName>) -> String {
    let names: Vec<&str> = lanes.into_iter().map(LaneName::as_str).collect();
    names.join(" and ")
}

fn tokens(n: u32) -> String {
    if n >= 1_000_000 && n.is_multiple_of(1_000_000) {
        format!("{}M", n / 1_000_000)
    } else if n >= 1_000 {
        format!("{}k", n / 1_000)
    } else {
        n.to_string()
    }
}

/// The window and effort a model gets, and whether the provider's listing or the built-in table
/// said so.
fn describe(info: &ModelInfo) -> String {
    let from = |source: FieldSource| match source {
        FieldSource::Discovered => "",
        FieldSource::StaticFallback => " (built-in table)",
    };
    let effort = match &info.supported_reasoning_efforts {
        Some(levels) if !levels.is_empty() => levels.join("/"),
        _ if info.reasoning_effort.value => "yes".to_string(),
        _ => "none".to_string(),
    };
    format!(
        "{} window{}, effort {effort}{}",
        tokens(info.context_window.value),
        from(info.context_window.source),
        from(info.reasoning_effort.source)
    )
}

fn source(s: FieldSource) -> &'static str {
    match s {
        FieldSource::Discovered => "provider",
        FieldSource::StaticFallback => "built-in table",
    }
}

fn model_json(agent: &AgentConfig, provider: &str, info: &ModelInfo, newer: &[Newer]) -> Value {
    json!({
        "id": info.id,
        "context_window": info.context_window.value,
        "context_window_from": source(info.context_window.source),
        "max_output_tokens": info.max_output_tokens.value,
        "effort": info.reasoning_effort.value,
        "effort_levels": info.supported_reasoning_efforts,
        "effort_from": source(info.reasoning_effort.source),
        "lanes_on_it": lanes_on(agent, provider, &info.id).iter().map(|l| l.as_str()).collect::<Vec<_>>(),
        "newer_than": newer_for(newer, provider, &info.id).iter().map(|l| l.as_str()).collect::<Vec<_>>(),
    })
}

fn newer_json(n: &Newer) -> Value {
    json!({
        "provider": n.provider,
        "model": n.model,
        "lanes": n.lanes.iter().map(|(l, m)| json!({"lane": l.as_str(), "on": m})).collect::<Vec<_>>(),
    })
}

fn lanes_json(agent: &AgentConfig) -> Value {
    let lane = |l: LaneName| {
        let lane = agent.lane(l);
        json!({"provider": lane.provider, "model": lane.model})
    };
    json!({"outward": lane(LaneName::Outward), "inner": lane(LaneName::Inner)})
}

fn switch(p: &Parsed, daemon: &Daemon, model: &str) -> ExecResult {
    let root = daemon.bundle().root();
    let agent = &daemon.bundle().agent;
    let provider_flag = flag(p, "provider");
    let lanes: Vec<LaneName> = match flag(p, "lane") {
        Some("outward") => vec![LaneName::Outward],
        Some("inner") => vec![LaneName::Inner],
        Some(_) => LANES.to_vec(),
        None => models::lanes_to_move(agent, model, provider_flag),
    };
    if lanes.is_empty() {
        let on: Vec<LaneName> = LANES
            .into_iter()
            .filter(|&l| {
                agent
                    .lane(l)
                    .model
                    .as_deref()
                    .is_some_and(|m| models::same_model(m, model))
            })
            .collect();
        if on.len() == LANES.len() {
            let summary = format!("Both lanes are already on {model}; nothing changed.");
            return done(
                agent,
                summary.clone(),
                summary,
                json!({"moved": []}),
                Vec::new(),
            );
        }
        return reply(
            failure(
                "models",
                "lane_ambiguous",
                format!(
                    "no lane is on an earlier release of `{model}` ({}), so it can't tell which lane to move",
                    current_lanes(agent)
                ),
                format!(
                    "say which: `{TOOL_NAME} models --bundle {} --use {model} --lane outward` (or `inner`, or `both`)",
                    root.display()
                ),
            ),
            String::new(),
        );
    }
    let Some(provider) = provider_flag
        .map(str::to_string)
        .or_else(|| agent.lane(lanes[0]).provider.clone())
    else {
        return reply(
            failure(
                "models",
                "provider_missing",
                format!("the `{}` lane names no provider", lanes[0].as_str()),
                format!(
                    "name one: `{TOOL_NAME} models --bundle {} --use {model} --lane {} --provider <provider>`",
                    root.display(),
                    lanes[0].as_str()
                ),
            ),
            String::new(),
        );
    };
    let request = Switch {
        lanes: lanes.clone(),
        provider: provider.clone(),
        model: model.to_string(),
    };
    match daemon.switch_lanes(&request) {
        Ok(moved) => {
            let froms: Vec<String> = moved
                .iter()
                .filter_map(|m| m.from.clone())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            let slowest = moved.iter().map(|m| m.answered_ms).max().unwrap_or(0);
            let running = if live_client_for(root).is_some() {
                format!(
                    " The running daemon uses it from its next turn; turns running now finish on {}.",
                    if froms.is_empty() {
                        "the model they started with".to_string()
                    } else {
                        froms.join(" and ")
                    }
                )
            } else {
                " No daemon is running; the agent uses it when it starts.".to_string()
            };
            let summary = format!(
                "Moved {} to {provider}/{model}{} after it answered a test request ({:.1}s).{running}",
                lane_names(lanes.iter().copied()),
                if froms.is_empty() {
                    String::new()
                } else {
                    format!(" from {}", froms.join(" and "))
                },
                slowest as f64 / 1000.0
            );
            let back: Vec<_> = moved
                .iter()
                .filter_map(|m| {
                    m.from.as_ref().map(|from| {
                        next_step(
                            format!(
                                "{TOOL_NAME} models --bundle {} --use {from} --lane {}",
                                root.display(),
                                m.lane.as_str()
                            ),
                            format!("put the {} lane back on {from}", m.lane.as_str()),
                        )
                    })
                })
                .collect();
            let mut next = vec![next_step(
                format!("{TOOL_NAME} status --bundle {} --json", root.display()),
                "see the lanes the agent runs on",
            )];
            next.extend(back);
            let data = json!({
                "provider": provider,
                "model": model,
                "moved": moved.iter().map(|m| json!({
                    "lane": m.lane.as_str(),
                    "from": m.from,
                    "test_answered_ms": m.answered_ms,
                })).collect::<Vec<_>>(),
            });
            done(agent, summary.clone(), summary, data, next)
        }
        Err(e) => {
            let unchanged = format!(
                "agent.json is unchanged, so the lanes stay on {}",
                current_lanes(agent)
            );
            let (code, fix) = match &e {
                SwitchError::NotOffered { .. } => (
                    "model_not_offered",
                    format!(
                        "pick one it lists: `{TOOL_NAME} models --bundle {}`",
                        root.display()
                    ),
                ),
                SwitchError::TestFailed { .. } => (
                    "model_test_failed",
                    format!(
                        "the error is the provider's own; fix what it names and run the same command again, or pick another from `{TOOL_NAME} models --bundle {}`",
                        root.display()
                    ),
                ),
                SwitchError::ChangedMeanwhile => (
                    "agent_json_changed",
                    format!(
                        "run `{TOOL_NAME} models --bundle {} --use {model}` again",
                        root.display()
                    ),
                ),
                SwitchError::Write(_) => (
                    "agent_json_write_failed",
                    format!(
                        "check that {} is writable and still valid JSON, then run the same command again",
                        root.join("agent.json").display()
                    ),
                ),
            };
            reply(
                failure(
                    "models",
                    code,
                    format!("{provider}/{model}: {e}; {unchanged}"),
                    fix,
                ),
                String::new(),
            )
        }
    }
}

fn done(
    agent: &AgentConfig,
    headline: String,
    text: String,
    data: Value,
    next: Vec<crate::ax::NextStep>,
) -> ExecResult {
    let mut out = OutcomeBuilder::done("models", &headline);
    out.target = Some(AxRef {
        kind: "agent".into(),
        id: agent.name.clone(),
        name: None,
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "asked the new model a test request with each moved lane's settings, then wrote agent.json and read its lanes back".into(),
    };
    out.data = Some(data);
    out.next = next;
    ExecResult::Outcome {
        outcome: Box::new(out),
        text,
    }
}
