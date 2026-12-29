//! `ouro-v2 models`: what this agent's own credential can use and what is newer than its lanes;
//! `--use <model>` moves lanes onto one after it answers a test request on each, and `--test`
//! asks the models the lanes already have.

use crate::ax::{AxErrorShape, AxRef, EXIT_USAGE, OutcomeBuilder, Postcondition};
use crate::backup_cli::reply;
use crate::memory_cli::shell_word;
use crate::restart_cli::nobody_there;
use crate::{ExecResult, Parsed, Reached, SOON, TOOL_NAME, failure, flag, has, next_step};
use ouro_core::ouro_cli::agent_word;
use ouro_daemon::control_api::{ControlClient, read_descriptor};
use ouro_daemon::credentials::SECOND_COPILOT;
use ouro_daemon::models::{self, Moved, Newer, Switch, SwitchError, TestFailure};
use ouro_daemon::providers::{
    LaneProbe, OURO_PROVIDERS, ProviderOffer, Silence, provider_settings, sign_in,
};
use ouro_daemon::{Daemon, DaemonError, SYNTHETIC_PROVIDER};
use ouro_mind::{AgentConfig, LaneName};
use ouro_providers::{FieldSource, ModelInfo};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

const LANES: [LaneName; 2] = [LaneName::Outward, LaneName::Inner];

pub(crate) fn run(p: &Parsed, daemon: &Daemon) -> ExecResult {
    if has(p, "second") {
        return test_second(p, daemon);
    }
    match (flag(p, "use"), has(p, "test")) {
        (Some(model), true) => reply(
            OutcomeBuilder::failed(
                "models",
                AxErrorShape {
                    code: "usage".into(),
                    exit: EXIT_USAGE,
                    thing: "--test".into(),
                    problem: "`--use` already tests the model it moves to; nothing changed".into(),
                    fix: Some(format!(
                        "leave out `--test` to move to {model}, or `--use` to test the models the lanes have"
                    )),
                    actor: Some("agent-runnable".into()),
                    valid: None,
                    detail: None,
                },
            ),
            String::new(),
        ),
        (Some(model), false) => switch(p, daemon, model.trim()),
        (None, true) => test(p, daemon),
        (None, false) => list(daemon),
    }
}

/// `--test --second`: the agent's Copilot models asked with the second sign-in. A running daemon
/// asks, since it remembers what its turns saw of that sign-in.
fn test_second(p: &Parsed, daemon: &Daemon) -> ExecResult {
    let more = ["use", "lane", "provider"]
        .into_iter()
        .find(|more| flag(p, more).is_some());
    if more.is_some() || !has(p, "test") {
        let shape = AxErrorShape {
            code: "usage".into(),
            exit: EXIT_USAGE,
            thing: "--second".into(),
            problem: "`--second` goes with `--test` alone; nothing was asked".into(),
            fix: Some(format!("run `{TOOL_NAME} models --test --second`")),
            actor: Some("agent-runnable".into()),
            valid: None,
            detail: None,
        };
        return reply(OutcomeBuilder::failed("models", shape), String::new());
    }
    let root = daemon.bundle().root();
    let asked = read_descriptor(root).map(|desc| {
        ControlClient::from_descriptor(&desc).action("test_second_sign_in", &json!({}))
    });
    let (tested, noted) = match asked {
        Some(Ok(answer)) => (answer["tested"].clone(), true),
        Some(Err(e)) if !nobody_there(&e) => {
            let fix = format!(
                "if it is a 404, the daemon is older than this command: run `{TOOL_NAME} down` and `{TOOL_NAME} up` for this agent, then this again"
            );
            let problem = format!("the running daemon couldn't ask: {e}");
            return reply(
                failure("models", "model_unanswered", problem, fix),
                String::new(),
            );
        }
        _ => (daemon.test_second_sign_in(), false),
    };
    second_tested(&daemon.bundle().agent, &agent_word(root), tested, noted)
}

fn second_tested(agent: &AgentConfig, word: &str, tested: Value, noted: bool) -> ExecResult {
    let store = sign_in(word, SECOND_COPILOT);
    if tested["stored"] == false {
        let problem = "the agent has no second Copilot sign-in".to_string();
        let mut out = failure(
            "models",
            "credential_required",
            problem,
            format!("store one: {store}"),
        );
        out.data = Some(tested);
        return reply(out, String::new());
    }
    let asked = tested["asked"].as_array().map_or(&[][..], Vec::as_slice);
    let mut lines = vec![format!("Asked with `{SECOND_COPILOT}` only:")];
    lines.extend(asked.iter().map(|one| {
        let what = one["what"].as_str().unwrap_or_default();
        match one["answered_ms"].as_u64() {
            Some(ms) => format!("{what}: answered in {ms} ms"),
            None => format!(
                "{what}: no answer: {}",
                one["error"].as_str().unwrap_or("none")
            ),
        }
    }));
    let all = !asked.is_empty() && asked.iter().all(|one| one["answered_ms"].is_u64());
    if !all {
        let fix = format!(
            "if GitHub refuses the sign-in, store another: {store}. If GitHub is down or limiting requests, wait and run this again"
        );
        let mut out = failure(
            "models",
            "model_unanswered",
            lines.join("; ").replacen(":; ", ": ", 1),
            fix,
        );
        out.data = Some(tested);
        return reply(out, String::new());
    }
    lines.push(if noted {
        "The running daemon has noted it.".into()
    } else {
        "No daemon is running to note it.".into()
    });
    checked(agent, lines.join("\n"), tested, None)
}

/// `--test`: one short live request to each model in the lanes' chains. A provider none of whose
/// models answered, or that no lane uses, is asked for its model list, which tells a refused
/// credential from a model that is gone. Don't call back a provider we couldn't connect to.
fn test(p: &Parsed, daemon: &Daemon) -> ExecResult {
    let agent = &daemon.bundle().agent;
    let only = flag(p, "provider");
    if let Some(provider) = only
        && provider != SYNTHETIC_PROVIDER
        && !on_v2(provider)
    {
        let shape = AxErrorShape {
            code: "usage".into(),
            exit: EXIT_USAGE,
            thing: format!("--provider {provider}"),
            problem: "ouro-v2 has no such provider; nothing was tested".into(),
            fix: Some(format!("pick one of: {}", OURO_PROVIDERS.join(", "))),
            actor: Some("agent-runnable".into()),
            valid: Some(OURO_PROVIDERS.map(String::from).to_vec()),
            detail: None,
        };
        return reply(OutcomeBuilder::failed("models", shape), String::new());
    }
    let lane = flag(p, "lane").filter(|l| *l != "both");
    let probes = daemon.probe_lane_models(&|l, provider| {
        lane.is_none_or(|want| want == l.as_str()) && only.is_none_or(|want| want == provider)
    });
    let mut silent: Vec<&str> = probes
        .iter()
        .filter(|p| {
            p.answered
                .as_ref()
                .is_err_and(|e| e.cause != Silence::Unreachable)
        })
        .map(|p| p.provider.as_str())
        .collect();
    if probes.is_empty() {
        silent.extend(only.filter(|p| *p != SYNTHETIC_PROVIDER));
    }
    silent.retain(|provider| {
        !probes
            .iter()
            .any(|p| p.provider == *provider && p.answered.is_ok())
    });
    silent.sort_unstable();
    silent.dedup();
    let listed = silent
        .into_iter()
        .map(|provider| {
            let models = daemon.provider_offer(provider).map(|o| o.models.len());
            (provider.to_string(), models)
        })
        .collect();
    let unset: Vec<LaneName> = LANES
        .into_iter()
        .filter(|l| only.is_none() && lane.is_none_or(|want| want == l.as_str()))
        .filter(|l| agent.lane(*l).provider.is_none() || agent.lane(*l).model.is_none())
        .collect();
    tested(
        agent,
        daemon.bundle().root(),
        &Found {
            probes,
            listed,
            unset,
            only: only.map(str::to_string),
        },
    )
}

type Listed = BTreeMap<String, Result<usize, String>>;

/// Whether ouro-v2 has this provider; an `agent.json` written for v1 can name others.
fn on_v2(provider: &str) -> bool {
    !matches!(
        provider_settings(provider, ""),
        Err(DaemonError::UnsupportedProvider(_))
    )
}

/// What `--test` learned.
struct Found {
    probes: Vec<LaneProbe>,
    listed: Listed,
    unset: Vec<LaneName>,
    /// The one provider asked about, whose models are then all that was tested.
    only: Option<String>,
}

/// What the test found: every model answered, one doesn't though its lane (or the provider asked
/// about) still can (exit 3), or a lane or that provider can't answer at all (exit 1).
fn tested(agent: &AgentConfig, root: &Path, found: &Found) -> ExecResult {
    let Found {
        probes,
        listed,
        unset,
        only,
    } = found;
    let fixes = Fixes { root, listed };
    let mut lines: Vec<String> = Vec::new();
    for p in probes {
        lines.push(match &p.answered {
            Ok(ms) => format!("{}: answered in {ms} ms", which(p)),
            Err(e) => format!("{}: no answer: {}", which(p), e.why),
        });
    }
    let unused = |provider: &str| !probes.iter().any(|p| p.provider == provider);
    for (provider, models) in listed {
        let no_lane = if unused(provider) {
            "; no tested lane uses it"
        } else {
            ""
        };
        lines.push(match models {
            Ok(n) => format!("{provider}: took the credential and lists {n} model(s){no_lane}"),
            Err(why) => format!("{provider}: could not list its models: {why}{no_lane}"),
        });
    }

    // The code and the fix for what can't answer.
    let mut stuck: Option<(&str, String)> = None;
    if only.is_some() {
        let silent = probes.iter().find(|p| p.answered.is_err());
        if probes.iter().all(|p| p.answered.is_err()) {
            let refused = listed.iter().find(|(p, r)| unused(p) && r.is_err());
            stuck = silent
                .map(|p| fixes.probe(p))
                .or_else(|| refused.map(|(p, _)| fixes.sign_in(p)))
                .map(|fix| ("model_unanswered", fix));
        }
    } else {
        for lane in LANES {
            if unset.contains(&lane) {
                lines.push(format!("{}: no provider and model are set", lane.as_str()));
                stuck.get_or_insert_with(|| ("provider_missing", fixes.set(lane.as_str())));
                continue;
            }
            // The built-in synthetic model is never asked, and always answers.
            if agent.lane(lane).provider.as_deref() == Some(SYNTHETIC_PROVIDER) {
                continue;
            }
            let chain: Vec<&LaneProbe> =
                probes.iter().filter(|p| p.lane == lane.as_str()).collect();
            let Some(end) = chain.iter().find(|p| !p.turn_goes_on()).or(chain.first()) else {
                continue;
            };
            if end.answered.is_ok() {
                continue;
            }
            if chain.iter().any(|p| p.answered.is_ok()) {
                lines.push(format!(
                    "{}: its turns fail at {}/{}, before the fallback that answered",
                    lane.as_str(),
                    end.provider,
                    end.model
                ));
            }
            stuck.get_or_insert_with(|| ("model_unanswered", fixes.probe(end)));
        }
    }

    let data = json!({
        "lanes": probes.iter().map(|p| json!({
            "lane": p.lane, "provider": p.provider, "model": p.model, "fallback": p.fallback,
            "answered_ms": p.answered.as_ref().ok(),
            "error": p.answered.as_ref().err().map(|e| &e.why),
            "busy": p.answered.as_ref().is_err_and(|e| e.cause == Silence::Busy),
        })).collect::<Vec<_>>(),
        "unset": unset.iter().map(|l| l.as_str()).collect::<Vec<_>>(),
        "providers": listed.iter().map(|(p, r)| json!({
            "provider": p, "models": r.as_ref().ok(), "error": r.as_ref().err(),
        })).collect::<Vec<_>>(),
    });
    if lines.is_empty() {
        let summary = "Nothing to test: the built-in synthetic model needs no provider.";
        return checked(agent, summary.into(), data, None);
    }
    match stuck {
        Some((code, fix)) => {
            let mut out = failure("models", code, lines.join("; "), fix);
            out.data = Some(data);
            reply(out, String::new())
        }
        None => {
            let silent = probes.iter().find(|p| p.answered.is_err());
            checked(
                agent,
                lines.join("\n"),
                data,
                silent.map(|p| fixes.probe(p)),
            )
        }
    }
}

fn which(p: &LaneProbe) -> String {
    let fallback = if p.fallback { " fallback" } else { "" };
    format!("{}{fallback} {}/{}", p.lane, p.provider, p.model)
}

/// What to do about what a test found, for the agent at `root`.
struct Fixes<'a> {
    root: &'a Path,
    listed: &'a Listed,
}

impl Fixes<'_> {
    fn agent(&self) -> String {
        agent_word(self.root)
    }

    fn set(&self, lane: &str) -> String {
        format!(
            "choose one: `ouro use --agent {} --lane {lane} --provider <provider> --model <model>`",
            self.agent()
        )
    }

    /// For a model that didn't answer.
    fn probe(&self, p: &LaneProbe) -> String {
        let (agent, provider, lane) = (self.agent(), &p.provider, p.lane);
        let cause = p.answered.as_ref().err().map(|e| e.cause);
        let another = |provider: &str| {
            if p.fallback {
                format!(
                    "change that model under providerFallback in {}",
                    self.root.join("agent.json").display()
                )
            } else if provider.starts_with('<') || OURO_PROVIDERS.contains(&provider) {
                format!(
                    "`ouro use --agent {agent} --lane {lane} --provider {provider} --model <model>`"
                )
            } else {
                format!(
                    "`ouro models --agent {agent} --lane {lane} --provider {provider} --use <model>`"
                )
            }
        };
        match cause {
            _ if !on_v2(provider) => format!(
                "ouro-v2 has no provider called {provider}, so move to one of {}: {}",
                OURO_PROVIDERS.join(", "),
                another("<provider>")
            ),
            Some(Silence::Busy) => format!(
                "wait and run this again: {provider} is turning requests away, so see what else uses that account and whether the provider reports an outage"
            ),
            Some(Silence::Unreachable) => p.network_fix(&agent),
            Some(Silence::OutOfQuota) => format!(
                "the {provider} account has no quota or credit left: add some or wait for it to renew, or use another provider: {}",
                another("<provider>")
            ),
            Some(Silence::NotBuilt) => self.sign_in(provider),
            _ if matches!(self.listed.get(provider), Some(Err(_))) => self.sign_in(provider),
            _ => format!(
                "the credential works, so pick another model from `ouro models --agent {agent}`: {}",
                another(provider)
            ),
        }
    }

    fn sign_in(&self, provider: &str) -> String {
        let command = if OURO_PROVIDERS.contains(&provider) {
            format!("ouro auth --agent {} --provider {provider}", self.agent())
        } else {
            format!(
                "{TOOL_NAME} auth --bundle {} --provider {provider} --credential-stdin",
                shell_word(&self.root.display().to_string())
            )
        };
        format!(
            "if the credential is missing or was turned down, sign in again: `{command}`; otherwise check that this machine is online and the provider is up"
        )
    }
}

fn checked(agent: &AgentConfig, text: String, data: Value, fix: Option<String>) -> ExecResult {
    let headline = text.replace('\n', "; ");
    let mut out = OutcomeBuilder::done("models", headline);
    out.target = Some(AxRef {
        kind: "agent".into(),
        id: agent.name.clone(),
        name: None,
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "sent each model one short request with this agent's own stored credential".into(),
    };
    out.findings = fix.is_some();
    out.data = Some(data);
    let text = match fix {
        Some(fix) => {
            if let Some(data) = out.data.as_mut() {
                data["fix"] = json!(fix);
            }
            format!("{text}\nIt can still answer. Fix: {fix}")
        }
        None => text,
    };
    ExecResult::Outcome {
        outcome: Box::new(out),
        text,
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
            let running = if !matches!(Reached::look(root, SOON), Reached::Gone) {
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
            let back = ways_back(root, &moved);
            let text = back.iter().fold(summary.clone(), |text, (command, why)| {
                format!("{text}\nTo {why}: {command}")
            });
            let mut next = vec![next_step(
                format!("{TOOL_NAME} status --bundle {} --json", root.display()),
                "see the lanes the agent runs on",
            )];
            next.extend(
                back.into_iter()
                    .map(|(command, why)| next_step(command, why)),
            );
            let data = json!({
                "provider": provider,
                "model": model,
                "moved": moved.iter().map(|m| json!({
                    "lane": m.lane.as_str(),
                    "from": m.from,
                    "from_provider": m.from_provider,
                    "test_answered_ms": m.answered_ms,
                })).collect::<Vec<_>>(),
            });
            done(agent, summary, text, data, next)
        }
        Err(e) => {
            let unchanged = format!(
                "agent.json is unchanged, so the lanes stay on {}",
                current_lanes(agent)
            );
            let (code, fix) = code_and_fix(&e, root, &request);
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

/// For each lane moved, the command that puts it back and what that does.
fn ways_back(root: &Path, moved: &[Moved]) -> Vec<(String, String)> {
    moved
        .iter()
        .filter_map(|m| {
            let from = m.from.as_ref()?;
            // Without its provider the model would be looked for at the one the lane is on now.
            let provider = shell_word(m.from_provider.as_ref()?);
            let lane = m.lane.as_str();
            Some((
                format!(
                    "{TOOL_NAME} models --bundle {} --use {} --lane {lane} --provider {provider}",
                    shell_word(&root.display().to_string()),
                    shell_word(from)
                ),
                format!("put the {lane} lane back on {from}"),
            ))
        })
        .collect()
}

/// The error code for a switch that changed nothing, and what to do about it.
fn code_and_fix(error: &SwitchError, root: &Path, asked: &Switch) -> (&'static str, String) {
    let bundle = shell_word(&root.display().to_string());
    match error {
        SwitchError::NotOffered { .. } => (
            "model_not_offered",
            format!("pick one it lists: `{TOOL_NAME} models --bundle {bundle}`"),
        ),
        SwitchError::NoCredential { provider } => {
            let sign_in = if OURO_PROVIDERS.contains(&provider.as_str()) {
                format!(
                    "sign in with `ouro auth --agent {} --provider {provider}`, or ",
                    agent_word(root)
                )
            } else {
                String::new()
            };
            (
                "credential_required",
                format!(
                    "{sign_in}pipe its credential into `{TOOL_NAME} auth --bundle {bundle} --provider {provider} --credential-stdin`, then run the same command again"
                ),
            )
        }
        SwitchError::TestFailed { cause, .. } => {
            let first = match cause {
                TestFailure::RateLimited { retry_after_ms } => {
                    TestFailure::leave_it(*retry_after_ms)
                }
                TestFailure::Unavailable => "wait a few minutes".into(),
                TestFailure::Unreachable => {
                    "check this machine's network connection and the provider's address".into()
                }
                TestFailure::Refused => "the error is the provider's own; fix what it names".into(),
            };
            (
                "model_test_failed",
                format!(
                    "{first} and run the same command again, or pick another from `{TOOL_NAME} models --bundle {bundle}`"
                ),
            )
        }
        SwitchError::ChangedMeanwhile => {
            let lane = match asked.lanes.as_slice() {
                [one] => one.as_str(),
                _ => "both",
            };
            (
                "agent_json_changed",
                format!(
                    "run it again: `{TOOL_NAME} models --bundle {bundle} --use {} --lane {lane} --provider {}`",
                    shell_word(&asked.model),
                    shell_word(&asked.provider)
                ),
            )
        }
        SwitchError::Write(_) => (
            "agent_json_write_failed",
            format!(
                "check that {} is writable and still valid JSON, then run the same command again",
                root.join("agent.json").display()
            ),
        ),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_way_back_names_the_lane_and_the_provider_it_was_on() {
        let moved = |lane, from: Option<&str>, provider: Option<&str>| Moved {
            lane,
            from: from.map(str::to_string),
            from_provider: provider.map(str::to_string),
            answered_ms: 1,
        };
        let back = ways_back(
            Path::new("/a b/x.ouro"),
            &[
                moved(
                    LaneName::Outward,
                    Some("claude-opus-5.6"),
                    Some("anthropic"),
                ),
                moved(LaneName::Inner, Some("claude-opus-5.6"), None),
                moved(LaneName::Inner, None, None),
            ],
        );
        assert_eq!(
            back,
            [(
                "ouro-v2 models --bundle '/a b/x.ouro' --use claude-opus-5.6 --lane outward --provider anthropic".to_string(),
                "put the outward lane back on claude-opus-5.6".to_string()
            )]
        );
    }

    #[test]
    fn a_missing_credential_names_a_sign_in_that_v2_reads() {
        let fix = |provider: &str| {
            let asked = Switch {
                lanes: LANES.to_vec(),
                provider: provider.into(),
                model: "m".into(),
            };
            let error = SwitchError::NoCredential {
                provider: provider.into(),
            };
            code_and_fix(&error, Path::new("/x.ouro"), &asked).1
        };
        for provider in ["github-copilot", "minimax"] {
            let fix = fix(provider);
            assert!(fix.contains(&format!("`ouro auth --agent x --provider {provider}`, or")));
            assert!(fix.contains(&format!("--provider {provider} --credential-stdin`")));
        }
        assert!(fix("openai").starts_with("pipe its credential into"));
    }

    #[test]
    fn what_to_do_about_a_failed_test_fits_the_failure() {
        let fix = |cause| {
            let asked = Switch {
                lanes: LANES.to_vec(),
                provider: "minimax".into(),
                model: "m".into(),
            };
            let error = SwitchError::TestFailed {
                lane: LaneName::Inner,
                error: "x".into(),
                cause,
            };
            code_and_fix(&error, Path::new("/x.ouro"), &asked).1
        };
        let limited = |retry_after_ms| fix(TestFailure::RateLimited { retry_after_ms });
        assert!(limited(None).starts_with("wait a few minutes"));
        assert!(limited(Some(3_600_000)).starts_with("wait 60 minutes"));
        assert!(fix(TestFailure::Unavailable).starts_with("wait a few minutes"));
        assert!(fix(TestFailure::Unreachable).contains("network"));
        assert!(fix(TestFailure::Refused).contains("fix what it names"));
    }

    #[test]
    fn a_retry_asks_for_the_same_lanes_and_provider() {
        let fix = |lanes: &[LaneName]| {
            let asked = Switch {
                lanes: lanes.to_vec(),
                provider: "minimax".into(),
                model: "MiniMax-M2.5".into(),
            };
            code_and_fix(&SwitchError::ChangedMeanwhile, Path::new("/x.ouro"), &asked).1
        };
        assert!(
            fix(&[LaneName::Inner]).contains("--use MiniMax-M2.5 --lane inner --provider minimax`")
        );
        assert!(fix(&LANES).contains("--lane both --provider minimax`"));
    }

    fn asked(
        lane: &'static str,
        provider: &str,
        fallback: bool,
        answered: Result<u64, Silence>,
    ) -> LaneProbe {
        LaneProbe {
            lane,
            provider: provider.into(),
            model: "m1".into(),
            fallback,
            answered: answered.map_err(|cause| ouro_daemon::providers::Unanswered {
                why: "its own words".into(),
                cause,
            }),
        }
    }

    type Listing<'a> = (&'a str, Result<usize, &'a str>);

    /// The exit code, what a person reads, and the outcome as JSON.
    fn result(
        probes: &[LaneProbe],
        listed: &[Listing],
        unset: &[LaneName],
        only: Option<&str>,
    ) -> (i32, String, Value) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("agent.json"), r#"{"version":2}"#).unwrap();
        let agent = ouro_mind::Bundle::load(dir.path()).unwrap().agent;
        let found = Found {
            probes: probes.to_vec(),
            listed: listed
                .iter()
                .map(|(p, r)| ((*p).to_string(), r.map_err(str::to_string)))
                .collect(),
            unset: unset.to_vec(),
            only: only.map(str::to_string),
        };
        match tested(&agent, Path::new("/b/ada.ouro"), &found) {
            ExecResult::Outcome { outcome, text } => (outcome.exit_code(), text, outcome.to_json()),
            _ => panic!("not an outcome"),
        }
    }

    #[test]
    fn a_test_of_the_second_sign_in_says_how_it_went() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("agent.json"), r#"{"version":2}"#).unwrap();
        let agent = ouro_mind::Bundle::load(dir.path()).unwrap().agent;
        let said = |tested: Value| match second_tested(&agent, "ada", tested, true) {
            ExecResult::Outcome { outcome, .. } => {
                (outcome.exit_code(), outcome.to_json().to_string())
            }
            _ => panic!("not an outcome"),
        };
        let ok = json!({"what": "m1", "answered_ms": 812, "error": null});
        let bad = json!({"what": "web search", "answered_ms": null, "error": "HTTP 403"});
        let tested = |asked: &[&Value]| said(json!({"stored": true, "asked": asked}));
        let (exit, text) = tested(&[&ok]);
        assert_eq!(exit, 0, "{text}");
        for has in [
            "Asked with `github-copilot-second` only",
            "m1: answered in 812 ms",
            "The running daemon has noted it.",
        ] {
            assert!(text.contains(has), "{text}");
        }
        let (exit, text) = tested(&[&ok, &bad]);
        assert_eq!(exit, 1, "{text}");
        assert!(
            text.contains("only: m1: answered in 812 ms; web search: no answer: HTTP 403"),
            "{text}"
        );
        let (exit, text) = said(json!({"stored": false, "asked": []}));
        assert_eq!(exit, 1, "{text}");
        assert!(text.contains("--second --credential-stdin"), "{text}");
    }

    #[test]
    fn a_test_says_which_models_answered() {
        let (exit, text, _) = result(
            &[
                asked("outward", "anthropic", false, Ok(812)),
                asked("inner", "minimax", false, Ok(90)),
            ],
            &[],
            &[],
            None,
        );
        assert_eq!(exit, 0, "{text}");
        assert_eq!(
            text,
            "outward anthropic/m1: answered in 812 ms\ninner minimax/m1: answered in 90 ms"
        );
    }

    #[test]
    fn a_dead_fallback_is_a_finding_while_its_lane_still_answers() {
        let (exit, text, _) = result(
            &[
                asked("outward", "anthropic", false, Ok(812)),
                asked("outward", "minimax", true, Err(Silence::NotOffered)),
            ],
            &[("minimax", Ok(4))],
            &[],
            None,
        );
        assert_eq!(exit, 3, "{text}");
        assert!(text.contains("It can still answer"), "{text}");
        assert!(text.contains("providerFallback in "), "{text}");
        assert!(!text.contains("sign in"), "{text}");
    }

    #[test]
    fn a_working_fallback_counts_only_when_a_turn_would_reach_it() {
        let behind = |cause| {
            result(
                &[
                    asked("outward", "anthropic", false, Err(cause)),
                    asked("outward", "minimax", true, Ok(90)),
                ],
                &[("anthropic", Err("401"))],
                &[],
                None,
            )
        };
        for cause in [Silence::Refused, Silence::NotBuilt] {
            let (exit, text, _) = behind(cause);
            assert_eq!(exit, 1, "{cause:?}: {text}");
            assert!(
                text.contains("fail at anthropic/m1, before the fallback that answered"),
                "{text}"
            );
            assert!(
                text.contains("ouro auth --agent ada --provider anthropic`"),
                "{text}"
            );
        }
        for cause in [
            Silence::Busy,
            Silence::Unreachable,
            Silence::OutOfQuota,
            Silence::NotOffered,
        ] {
            let (exit, text, _) = behind(cause);
            assert_eq!(exit, 3, "{cause:?}: {text}");
        }
        // A fallback with no credential is left out of the chain, so the next one is reached.
        let (exit, text, _) = result(
            &[
                asked("outward", "anthropic", false, Err(Silence::Busy)),
                asked("outward", "openai-codex", true, Err(Silence::NotBuilt)),
                asked("outward", "minimax", true, Ok(90)),
            ],
            &[("openai-codex", Err("none is stored"))],
            &[],
            None,
        );
        assert_eq!(exit, 3, "{text}");
    }

    #[test]
    fn a_lane_that_cannot_answer_fails_with_the_command_that_fixes_that_cause() {
        let inner = |cause, listed: &[Listing]| {
            result(
                &[asked("inner", "anthropic", false, Err(cause))],
                listed,
                &[],
                None,
            )
        };
        let (exit, text, v) = inner(Silence::NotOffered, &[("anthropic", Ok(9))]);
        assert_eq!(exit, 1, "{text}");
        assert_eq!(v["error"]["code"], "model_unanswered", "{v}");
        assert!(
            text.contains("ouro use --agent ada --lane inner --provider anthropic --model"),
            "{text}"
        );

        let (exit, text, _) = inner(Silence::Refused, &[("anthropic", Err("401"))]);
        assert_eq!(exit, 1, "{text}");
        assert!(text.contains("ouro auth --agent ada --provider anthropic`"));

        let (exit, text, _) = inner(Silence::Busy, &[("anthropic", Err("429"))]);
        assert_eq!(exit, 1, "{text}");
        assert!(text.contains("wait and run this again"), "{text}");
        assert!(!text.contains("sign in"), "{text}");

        let (exit, text, v) = inner(Silence::Unreachable, &[]);
        assert_eq!(exit, 1, "{text}");
        assert_eq!(v["data"]["lanes"][0]["busy"], false, "{v}");
        assert!(text.contains("network"), "{text}");
        assert!(
            text.contains("ouro models --agent ada --test --lane inner"),
            "{text}"
        );
        assert!(!text.contains("sign in"), "{text}");

        let (exit, text, _) = inner(Silence::OutOfQuota, &[("anthropic", Ok(9))]);
        assert_eq!(exit, 1, "{text}");
        assert!(text.contains("no quota or credit left"), "{text}");
        assert!(text.contains("--lane inner --provider <provider>"));
    }

    #[test]
    fn a_provider_only_v1_has_is_replaced_instead_of_signed_in_to() {
        let azure = [asked("outward", "azure", false, Err(Silence::NotBuilt))];
        let (exit, text, _) = result(&azure, &[("azure", Err("none is stored"))], &[], None);
        assert_eq!(exit, 1, "{text}");
        assert!(text.contains("--lane outward --provider <provider>"));
        assert!(!text.contains("sign in"), "{text}");
    }

    #[test]
    fn the_fix_is_for_the_lane_that_cannot_answer() {
        let fallback_gone = [
            asked("outward", "anthropic", false, Ok(812)),
            asked("outward", "minimax", true, Err(Silence::NotOffered)),
        ];
        let mut probes = fallback_gone.to_vec();
        probes.push(asked("inner", "anthropic", false, Err(Silence::Busy)));
        let (exit, text, _) = result(&probes, &[("minimax", Ok(4))], &[], None);
        assert_eq!(exit, 1, "{text}");
        assert!(!text.contains("providerFallback"), "{text}");

        let unset = [LaneName::Inner];
        let (exit, text, v) = result(&fallback_gone, &[("minimax", Ok(4))], &unset, None);
        assert_eq!(exit, 1, "{text}");
        assert_eq!(v["error"]["code"], "provider_missing", "{v}");
        assert!(text.contains("ouro use --agent ada --lane inner"), "{text}");
    }

    #[test]
    fn asking_about_one_provider_judges_only_that_provider() {
        let retired_in_one_lane = [
            asked("outward", "anthropic", false, Ok(812)),
            asked("inner", "anthropic", true, Err(Silence::NotOffered)),
        ];
        let (exit, text, _) = result(&retired_in_one_lane, &[], &[], Some("anthropic"));
        assert_eq!(exit, 3, "{text}");
        let (exit, text, _) = result(&retired_in_one_lane[1..], &[], &[], Some("anthropic"));
        assert_eq!(exit, 1, "{text}");
    }

    #[test]
    fn a_provider_no_lane_uses_is_tested_by_its_model_list() {
        let ask = |provider, listed| result(&[], &[(provider, listed)], &[], Some(provider));
        let (exit, text, _) = ask("minimax", Ok(4));
        assert_eq!(exit, 0, "{text}");
        assert_eq!(
            text,
            "minimax: took the credential and lists 4 model(s); no tested lane uses it"
        );
        let (exit, text, _) = ask("minimax", Err("401"));
        assert_eq!(exit, 1, "{text}");
        assert!(text.contains("ouro auth --agent ada --provider minimax`"));
        // `ouro auth` doesn't take a name only the engine knows.
        let (_, text, _) = ask("openai", Err("401"));
        assert!(text.contains("ouro-v2 auth --bundle "), "{text}");
    }

    #[test]
    fn a_lane_with_no_model_is_named_with_the_command_that_sets_one() {
        let unset = [LaneName::Outward];
        let (exit, _, _) = result(
            &[asked("inner", "minimax", false, Ok(90))],
            &[],
            &unset,
            None,
        );
        assert_eq!(
            exit, 1,
            "the lane that answers doesn't hide the one with no model"
        );
        let (exit, text, v) = result(&[], &[], &unset, None);
        assert_eq!(exit, 1, "{text}");
        assert_eq!(v["error"]["code"], "provider_missing", "{v}");
        assert!(
            text.contains("ouro use --agent ada --lane outward"),
            "{text}"
        );
    }
}
