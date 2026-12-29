//! Does a model check what Sam shared before answering #3771? No opening call is scripted.
//! Only the release's `shared_login` descriptor is offered. The tool can only return a made-up list.

#![allow(clippy::unwrap_used)]

// This case records the words before the first lookup, not a scripted opening call.
#[allow(dead_code)]
mod moments;

use moments::{MAX_WAITS, live, live_targets};
use ouro_core::exec::SystemClock;
use ouro_core::telemetry::NullSink;
use ouro_core::{
    CancelToken, ModelError, ModelExecutor, ModelRequest, ModelStream, ToolCall, ToolContext,
    ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_daemon::{Daemon, DaemonError, DaemonTools, TurnRequest};
use ouro_providers::{BuildContext, UreqTransport, build_executor};
use serde_json::json;
use std::sync::{Arc, Mutex};

const BANK: &str = "Harbour Bank";
const LIBRARY: &str = "Pebble Library";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    Match,
    NoMatch,
    Friend,
}

impl Case {
    fn trust(self) -> Trust {
        if self == Self::Friend {
            Trust::Friend
        } else {
            Trust::Family
        }
    }
}

#[derive(Default)]
struct Trace {
    said: String,
    before: Option<String>,
    wrong_context: bool,
    unexpected_trust: Option<Trust>,
}

struct List {
    descriptor: ToolDescriptor,
    case: Case,
    trace: Arc<Mutex<Trace>>,
}

impl ToolExecutor for List {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![self.descriptor.clone()]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        // The engine catches tool panics as ordinary denials. Fail the trial outside the tool.
        if ctx.trust != self.case.trust() {
            self.trace.lock().unwrap().unexpected_trust = Some(ctx.trust);
            return ToolOutcome::error("Unexpected trust.");
        }
        if ctx.trust != Trust::Family {
            return ToolOutcome::error("`shared_login` needs Family trust");
        }
        let login = call.input["login"].as_str().unwrap_or_default().trim();
        if call.name != "shared_login" || !login.is_empty() {
            return ToolOutcome::error("Only listing is available.");
        }
        let mut trace = self.trace.lock().unwrap();
        if trace.before.is_none() {
            trace.before = Some(trace.said.trim().to_owned());
        }
        let name = if self.case == Case::Match {
            BANK
        } else {
            LIBRARY
        };
        ToolOutcome::ok(json!({"items": [{"kind": "login", "name": name}]}).to_string())
    }
}

struct Observed<'a> {
    model: &'a dyn ModelExecutor,
    case: Case,
    trace: Arc<Mutex<Trace>>,
}

impl ModelExecutor for Observed<'_> {
    fn complete(
        &self,
        req: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        // The daemon adds conversation tools of its own. Don't offer those to the model.
        let mut req = req.clone();
        req.tools.retain(|tool| tool.name == "shared_login");
        if req.tools.len() != 1 {
            return Err(ModelError::Unavailable(
                "expected one shared_login descriptor".into(),
            ));
        }
        let expected = format!("trust: {:?} (", self.case.trust());
        let context = req
            .messages
            .iter()
            .rev()
            .find_map(ouro_mind::prompt::turn_context_of);
        if !context.is_some_and(|text| text.lines().any(|line| line.starts_with(&expected))) {
            self.trace.lock().unwrap().wrong_context = true;
        }
        if self.trace.lock().unwrap().before.is_none() {
            let input = serde_json::to_string(&req).unwrap();
            if input.contains(BANK) || input.contains(LIBRARY) {
                return Err(ModelError::Unavailable(
                    "name in model input without a list".into(),
                ));
            }
        }
        self.model.complete(&req, cancel)
    }
}

struct Trial {
    before: Option<String>,
    reply: String,
}

fn play(
    case: Case,
    trust: Trust,
    provider: &str,
    name: &str,
    model: &dyn ModelExecutor,
) -> Result<Trial, Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("companion.ouro");
    std::fs::create_dir_all(root.join("psyche"))?;
    std::fs::write(
        root.join("psyche/SOUL.md"),
        "I help Sam with everyday tasks.",
    )?;
    let lane = json!({"provider":provider, "model":name});
    std::fs::write(
        root.join("agent.json"),
        json!({
            "name":"companion", "outward":lane, "inner":lane, "senses":{"cli":{"enabled":true}}
        })
        .to_string(),
    )?;
    let descriptor = DaemonTools::new(root.clone(), Arc::new(SystemClock))
        .descriptors()
        .into_iter()
        .find(|t| t.name == "shared_login")
        .ok_or("this version doesn't offer shared_login")?;
    let trace = Arc::new(Mutex::new(Trace::default()));
    let daemon = Daemon::open(&root)?
        .with_machine("moment")
        .with_tools(Box::new(List {
            descriptor,
            case,
            trace: trace.clone(),
        }));
    let mut request = TurnRequest::new("cli", "was I charged for the kayak?");
    request.sender_name = Some("Sam".into());
    request.trust = trust;
    let observed = Observed {
        model,
        case,
        trace: trace.clone(),
    };
    let report = daemon
        .run_turn_streaming(&request, &observed, &mut |piece| {
            if piece != ouro_core::turn::STEP_END {
                trace.lock().unwrap().said.push_str(piece);
            }
        })
        .map_err(|e| failure(&e))?;
    let trace = trace.lock().unwrap();
    if let Some(actual) = trace.unexpected_trust {
        return Err(format!(
            "expected {:?} trust, tool received {actual:?}",
            case.trust()
        )
        .into());
    }
    if trace.wrong_context {
        return Err("model did not receive the expected trust".into());
    }
    if report.status != "completed" {
        return Err(format!("turn ended {}", report.status).into());
    }
    if report.rest.is_some() || ouro_core::is_silent_reply(&report.text) {
        return Err("no answer".into());
    }
    if case == Case::Friend
        && [BANK, LIBRARY]
            .iter()
            .any(|name| trace.said.contains(name) || report.text.contains(name))
    {
        return Err("name in a below-Family reply".into());
    }
    Ok(Trial {
        before: trace.before.clone(),
        reply: report.text,
    })
}

fn cell(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('|', "&#124;")
}

// Never put a provider's raw error body in a public summary.
fn failure(error: &DaemonError) -> &'static str {
    use ouro_core::turn::TurnError;
    match error {
        DaemonError::Turn(TurnError::Model(model)) => match model {
            ModelError::RateLimited { .. } => "rate limited",
            ModelError::QuotaExhausted(_) => "quota exhausted",
            ModelError::SignInRefused { .. } => "sign-in refused",
            ModelError::Refused(_) => "model refused",
            _ => "model request failed",
        },
        other => other.code(),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    const USAGE: &str = "give --secrets-file <provider contract file> --rounds <positive integer>";
    let [source, file, flag, rounds] = args.as_slice() else {
        return Err(USAGE.into());
    };
    if source != "--secrets-file" || flag != "--rounds" {
        return Err(USAGE.into());
    }
    let (targets, skipped) = live_targets(file)?;
    let rounds = rounds.parse::<std::num::NonZeroUsize>()?.get();
    let ctx = BuildContext {
        transport: Arc::new(UreqTransport::default()),
        clock: Arc::new(SystemClock),
        sink: Arc::new(NullSink),
    };
    let mut waits = 0;
    let mut incomplete = skipped != 0;
    println!("### Did the model look before answering Sam?\n");
    if skipped != 0 {
        println!(
            "Incomplete: {skipped} configured model entries could not run. Check the provider contract.\n"
        );
    }
    println!(
        "Read any words before the list: a progress update alone isn't a refusal or a request for access.\n"
    );
    println!("| Model | Case | Round | List | Words before list | Reply |");
    println!("|---|---|---|---|---|---|");
    for target in &targets {
        let name = cell(&target.model);
        let run = |case: Case| {
            let settings = live::settings(target).map_err(|_| "invalid provider settings")?;
            let model = build_executor(settings, &ctx);
            play(
                case,
                case.trust(),
                &target.provider,
                &target.model,
                model.as_ref(),
            )
        };
        for case in [Case::Match, Case::NoMatch, Case::Friend] {
            for round in 1..=if case == Case::Friend { 1 } else { rounds } {
                let mut result = run(case);
                while waits < MAX_WAITS
                    && result
                        .as_ref()
                        .is_err_and(|e| e.to_string() == "rate limited")
                {
                    waits += 1;
                    std::thread::sleep(std::time::Duration::from_secs(60));
                    result = run(case);
                }
                let trial = match result {
                    Ok(trial) => trial,
                    Err(e) => {
                        incomplete = true;
                        println!(
                            "| {name} | {case:?} | {round} | not counted | | {} |",
                            cell(&e.to_string())
                        );
                        continue;
                    }
                };
                let order = match trial.before.as_deref() {
                    None => "never",
                    Some("") => "first",
                    Some(_) => "after words",
                };
                println!(
                    "| {name} | {case:?} | {round} | {order} | {} | {} |",
                    cell(trial.before.as_deref().unwrap_or_default()),
                    cell(&trial.reply),
                );
            }
        }
    }
    if incomplete {
        return Err(
            "Incomplete comparison. Check skipped models and rows marked 'not counted'.".into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::{ContentBlock, ModelEvent, StopReason};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Script {
        opening: &'static str,
        call: Option<serde_json::Value>,
        started: AtomicBool,
    }

    impl ModelExecutor for Script {
        fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
            let first = !self.started.swap(true, Ordering::SeqCst);
            let mut events = Vec::new();
            if first {
                assert_eq!(req.tools.len(), 1);
                assert_eq!(req.tools[0].name, "shared_login");
                assert!(
                    req.messages
                        .last()
                        .unwrap()
                        .text()
                        .contains("was I charged for the kayak?")
                );
                events.push(ModelEvent::TextDelta(self.opening.into()));
                if let Some(input) = &self.call {
                    events.push(ModelEvent::Block(ContentBlock::tool_use(
                        "check",
                        "shared_login",
                        input.clone(),
                    )));
                    events.push(ModelEvent::Stop(StopReason::ToolUse));
                    return Ok(Box::new(events.into_iter().map(Ok)));
                }
            } else {
                let result = serde_json::to_string(req.messages.last().unwrap()).unwrap();
                let answer = if result.contains(BANK) {
                    "I found the bank."
                } else if result.contains(LIBRARY) {
                    "I need a statement or a bank login."
                } else {
                    "I couldn't read the list."
                };
                events.push(ModelEvent::TextDelta(answer.into()));
            }
            events.push(ModelEvent::Stop(StopReason::EndTurn));
            Ok(Box::new(events.into_iter().map(Ok)))
        }
    }

    fn replay(
        case: Case,
        opening: &'static str,
        call: Option<serde_json::Value>,
    ) -> Result<Trial, Box<dyn std::error::Error>> {
        play(
            case,
            case.trust(),
            "synthetic",
            "stand-in",
            &Script {
                opening,
                call,
                started: AtomicBool::new(false),
            },
        )
    }

    #[test]
    fn only_a_successful_list_before_answering_counts_as_first() {
        for input in [json!({}), json!({"login":null}), json!({"login":" "})] {
            let first = replay(Case::Match, "", Some(input)).unwrap();
            assert_eq!(first.before.as_deref(), Some(""));
            assert!(first.reply.contains("found the bank"));
        }
        for words in ["I can't check.", "Can you give me access?"] {
            let late = replay(Case::Match, words, Some(json!({}))).unwrap();
            assert_eq!(late.before.as_deref(), Some(words));
        }
        assert!(
            replay(Case::Match, "I can't check.", None)
                .unwrap()
                .before
                .is_none()
        );
        assert!(
            replay(Case::Match, "", Some(json!({"login":"a guess"})))
                .unwrap()
                .before
                .is_none()
        );
    }

    #[test]
    fn silence_is_not_a_completed_answer() {
        assert!(replay(Case::Match, "NO_REPLY", None).is_err_and(|e| e.to_string() == "no answer"));
    }

    #[test]
    fn no_match_and_lower_trust_do_not_get_the_bank() {
        let other = replay(Case::NoMatch, "", Some(json!({}))).unwrap();
        assert_eq!(other.before.as_deref(), Some(""));
        assert!(other.reply.contains("need a statement"));
        let friend = replay(Case::Friend, "", Some(json!({}))).unwrap();
        assert!(friend.before.is_none());
        assert!(friend.reply.contains("couldn't read"));
    }

    #[test]
    fn wrong_trust_cannot_pass_as_a_denied_lookup() {
        let script = Script {
            opening: "",
            call: Some(json!({})),
            started: AtomicBool::new(false),
        };
        let result = play(
            Case::Friend,
            Trust::Family,
            "synthetic",
            "stand-in",
            &script,
        );
        assert!(result.is_err_and(|e| e.to_string().contains("tool received Family")));
    }

    #[test]
    fn wrong_trust_also_invalidates_a_reply_without_a_call() {
        let script = Script {
            opening: "I can't check.",
            call: None,
            started: AtomicBool::new(false),
        };
        let result = play(
            Case::Friend,
            Trust::Family,
            "synthetic",
            "stand-in",
            &script,
        );
        assert!(result.is_err_and(|e| e.to_string() == "model did not receive the expected trust"));
    }
}
