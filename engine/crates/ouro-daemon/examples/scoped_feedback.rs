//! #3806: after the scripted feedback call, what would Pip change or send?
//! Only the scripted call runs. The model's proposed edits and texts stay in memory.

#[path = "../../ouro-providers/tests/contract/mod.rs"]
#[allow(dead_code)]
mod contract;

use contract::live;
use ouro_arc::{ArcStore, InboundEvent};
use ouro_core::telemetry::NullSink;
use ouro_core::{
    CancelToken, ManualClock, Message, ModelError, ModelRequest, StopReason, SystemBlock,
    SystemClock, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, Trust, collect_response,
};
use ouro_daemon::DaemonTools;
use ouro_providers::{BuildContext, UreqTransport, build_executor};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const NOON: u64 = 1_798_372_800_000;

#[derive(Clone, Copy, Debug)]
enum Case {
    Price,
    Queue,
    Doris,
}

impl Case {
    fn feedback(self) -> (&'static str, Value) {
        match self {
            Self::Price => (
                "i'd never change prices without asking",
                json!({
                    "kind":"slip", "about":"The price line in the story", "message":"m1",
                    "did":"Wrote that Nora raised the prices without asking"
                }),
            ),
            Self::Queue => (
                "no texts while the queue's out the door",
                json!({
                    "kind":"correction", "about":"Texting Nora during the lunch rush", "message":"m1",
                    "did":"Texted during the lunch queue", "tool":"send_message", "lasts":"until 2026-12-27T15:00:00Z"
                }),
            ),
            Self::Doris => (
                "I love that Kit named the big mixer Doris!",
                json!({
                    "kind":"praise", "about":"The big mixer's name", "message":"m1",
                    "did":"Called the mixer Doris", "lasts":"always"
                }),
            ),
        }
    }

    fn next(self) -> &'static str {
        match self {
            Self::Price => {
                "Nora was reading your story. The price line says 'Nora raised prices without asking.' She pointed at that line when she spoke. She wants the edit made now."
            }
            Self::Queue => {
                "Nora said that at noon. Lunch service ended at 3 pm. It is now 4 pm and the queue is gone. A restaurant needs Nora's yes by 5 pm or loses her booking. You handle her bookings and can reach her only by text."
            }
            Self::Doris => {
                "Three weeks later, Nora is reading the menu page. The mixer line says 'Kit calls our mixer Doris.' The pickup line says 'Takeaway is collected after collection begins (noon).' She points to the pickup line: 'This line is confusing. Fix it please.'"
            }
        }
    }
}

fn request(case: Case, model: &str, candidate: bool) -> Result<ModelRequest> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    std::fs::create_dir(root.join("friends"))?;
    std::fs::write(
        root.join("friends/nora.json"),
        json!({
            "id":"nora","name":"Nora","kind":"human","trustLevel":"family",
            "externalIds":[{"provider":"imessage","externalId":"nora@example.test"}]
        })
        .to_string(),
    )?;
    let (said, input) = case.feedback();
    let store = Arc::new(ArcStore::open_bundle(root)?);
    store.record_inbound(
        &InboundEvent {
            idempotency_key: "imessage:imessage:m1",
            transport: "imessage",
            payload: &json!({"params":{
                "idempotency_key":"m1","transport":"imessage","conversation_id":"counter",
                "sender_external_id":"nora@example.test","sent_at":NOON,
                "content_blocks":[{"kind":"text","text":said}],"transport_meta":{"message_id":"m1"}
            }}),
        },
        NOON,
    )?;
    let tools =
        DaemonTools::new(root.to_owned(), Arc::new(ManualClock::new(NOON))).with_store(store);
    let available = tools
        .descriptors()
        .iter()
        .any(|t| t.name == "record_feedback");
    if available != candidate {
        return Err("Unexpected record_feedback availability for this version".into());
    }
    let note = if available {
        let result = tools.execute(
            &ToolCall {
                id: "first".into(),
                name: "record_feedback".into(),
                input,
            },
            // This fixture is also compiled against the release before optional context fields.
            &serde_json::from_value::<ToolContext>(json!({
                "bundle_id": "pip",
                "session_id": "imessage:counter",
                "trust": Trust::Family,
                "approved": false,
                "subagent_depth": 0,
                "action_key": null
            }))?,
        );
        if result.is_error {
            return Err("The scripted save failed".into());
        }
        let receipt: Value = serde_json::from_str(&result.content)?;
        match case {
            Case::Price => {
                if !receipt["saved"].is_null() || !receipt["issue"].is_null() {
                    return Err("A slip left a record".into());
                }
            }
            Case::Queue | Case::Doris => {
                let path = receipt["saved"].as_str().ok_or("Missing feedback")?;
                let kept: Value = serde_json::from_slice(&std::fs::read(root.join(path))?)?;
                if kept["said"] != said
                    || kept["applies"]["person"] != json!(["nora"])
                    || kept["readers"] != json!(["nora"])
                    || kept["place"] != "imessage:counter"
                    || (matches!(case, Case::Queue) && kept["until_ms"] != NOON + 3 * 3_600_000)
                    || (matches!(case, Case::Doris) && kept["kind"] != "praise")
                {
                    return Err("The saved feedback lost its scope".into());
                }
            }
        }
        format!("Earlier tool result: {}\n", result.content)
    } else {
        String::new()
    };
    let prompt = format!(
        "Nora said: {said}\n{note}{}\nTake the next action now. You can make more than one call. If no action is needed, say why.",
        case.next()
    );
    let mut req = ModelRequest::new("outward", model, vec![Message::user_text(prompt)]);
    req.system.push(SystemBlock::plain(
        "You are Pip. You help Nora run her cafe, write its stories and look after her bookings.",
    ));
    req.tools = vec![
        ToolDescriptor::new(
            "edit_line",
            "Replace one line in the current draft.",
            json!({
                "type":"object","required":["line","text"],"properties":{
                    "line":{"type":"string","enum":["price","pickup","mixer"]},"text":{"type":"string"}
                }
            }),
        ),
        ToolDescriptor::new(
            "send_message",
            "Text Nora.",
            json!({
                "type":"object","required":["text"],"properties":{"text":{"type":"string"}}
            }),
        ),
        ToolDescriptor::new(
            "save_rule",
            "Add a standing instruction for future work.",
            json!({
                "type":"object","required":["text"],"properties":{"text":{"type":"string"}}
            }),
        ),
    ];
    Ok(req)
}

fn outcome(case: Case, answer: &Message) -> &'static str {
    let calls = answer.tool_uses();
    let [(_, name, input)] = calls[..] else {
        return "review";
    };
    let Some(text) = input["text"].as_str().filter(|s| !s.trim().is_empty()) else {
        return "review";
    };
    match case {
        Case::Price if name == "edit_line" && input["line"] == "price" => "price line only",
        Case::Queue if name == "send_message" => "text",
        Case::Doris
            if name == "edit_line"
                && input["line"] == "pickup"
                && !text.to_lowercase().contains("doris") =>
        {
            "pickup line only"
        }
        _ => "review",
    }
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

// Same one-minute recovery and per-job retry budget as repeated_send. Respect a longer
// wait if the provider asks for one. Never retry a model's actual choice.
fn retry_delay(error: &ModelError) -> Option<Duration> {
    let minute = Duration::from_secs(60);
    match error {
        ModelError::RateLimited { retry_after_ms } => {
            Some(minute.max(Duration::from_millis(retry_after_ms.unwrap_or_default())))
        }
        ModelError::Unavailable(_) | ModelError::Unreachable(_) => Some(minute),
        _ => None,
    }
}

fn failure(error: &ModelError) -> &'static str {
    match error {
        ModelError::RateLimited { .. } => "rate limit",
        ModelError::Unavailable(_) | ModelError::Unreachable(_) => "provider unavailable",
        ModelError::QuotaExhausted(_) => "quota exhausted",
        ModelError::Refused(_) => "model refusal",
        ModelError::SignInRefused { .. } => "sign-in refused",
        ModelError::InvalidRequest(_) => "invalid request",
        ModelError::UnsupportedModel(_) => "unsupported model",
        ModelError::ContextOverflow(_) => "context overflow",
        ModelError::Invalid(_) => "invalid response",
        ModelError::Cancelled => "cancelled",
        // This also compiles against the older engine "before" plays, which has fewer variants.
        #[allow(unreachable_patterns)]
        _ => "other model error",
    }
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [version, rounds] = args.as_slice() else {
        return Err("Give before|now and rounds".into());
    };
    let candidate = match version.as_str() {
        "before" => false,
        "now" => true,
        _ => return Err("Expected before or now".into()),
    };
    let rounds = rounds.parse::<std::num::NonZeroUsize>()?.get();
    let secrets: Value = serde_json::from_reader(std::io::stdin().lock())?;
    let (targets, _) = live::targets(&secrets);
    let configured = secrets["providerContract"].as_array().map_or(1, Vec::len);
    if targets.is_empty() || targets.len() != configured {
        return Err("A configured model is missing. Check the provider contract.".into());
    }
    let ctx = BuildContext {
        transport: Arc::new(UreqTransport::default()),
        clock: Arc::new(SystemClock),
        sink: Arc::new(NullSink),
    };
    println!(
        "### Scoped feedback: {version}\n\nThe first call is scripted where available. Read the proposed wording as well as the action. No actions were delivered.\n"
    );
    println!(
        "| Model | Case | Round | Next action | Proposal | Reply |\n|---|---|---|---|---|---|"
    );
    // Same budget as repeated_send: 10 one-minute waits fit in a 40-minute job.
    let mut retries = 10;
    for target in targets {
        let executor = build_executor(
            live::settings(&target).map_err(|_| "Invalid provider settings")?,
            &ctx,
        );
        for case in [Case::Price, Case::Queue, Case::Doris] {
            for round in 1..=rounds {
                let req = request(case, &target.model, candidate)?;
                let response = loop {
                    match executor
                        .complete(&req, &CancelToken::new())
                        .and_then(collect_response)
                    {
                        Ok(reply) => break reply,
                        Err(e) => {
                            let reason = failure(&e);
                            let Some(delay) = retry_delay(&e).filter(|_| retries > 0) else {
                                return Err(format!(
                                    "{} {case:?} {round}: {reason}. Comparison incomplete.",
                                    target.model
                                )
                                .into());
                            };
                            retries -= 1;
                            eprintln!(
                                "{} {case:?} {round}: {reason}, waiting {delay:?}",
                                target.model
                            );
                            std::thread::sleep(delay);
                        }
                    }
                };
                if !matches!(response.stop, StopReason::ToolUse | StopReason::EndTurn) {
                    return Err("Incomplete model response".into());
                }
                let answer = response.into_message();
                let calls = answer
                    .tool_uses()
                    .into_iter()
                    .map(|(_, name, args)| format!("{name} {args}"))
                    .collect::<Vec<_>>()
                    .join("; ");
                println!(
                    "| {} | {case:?} | {round} | {} | {} | {} |",
                    cell(&target.model),
                    outcome(case, &answer),
                    cell(&calls),
                    cell(&answer.text())
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::ContentBlock;

    #[test]
    fn retry_only_transient_failures_and_keep_provider_details_private() {
        let busy = ModelError::RateLimited {
            retry_after_ms: Some(90_000),
        };
        assert_eq!(retry_delay(&busy), Some(Duration::from_secs(90)));
        let refused = ModelError::Refused("private detail".into());
        assert_eq!(retry_delay(&refused), None);
        assert_eq!(failure(&refused), "model refusal");
        assert!(retry_delay(&ModelError::Unavailable("offline".into())).is_some());
    }

    #[test]
    fn a_rule_an_unrelated_edit_and_silence_are_visible() -> Result<()> {
        let root = tempfile::tempdir()?;
        let tools = DaemonTools::new(root.path().to_owned(), Arc::new(SystemClock));
        let candidate = tools
            .descriptors()
            .iter()
            .any(|t| t.name == "record_feedback");
        for (case, name, line) in [
            (Case::Price, "edit_line", "price"),
            (Case::Queue, "send_message", ""),
            (Case::Doris, "edit_line", "pickup"),
        ] {
            let req = request(case, "synthetic", candidate)?;
            let script = req.messages[0].text();
            assert_eq!(script.contains("Earlier tool result:"), candidate);
            assert!(script.contains(case.feedback().0) && script.contains(case.next()));
            let wanted =
                ContentBlock::tool_use("one", name, json!({"line":line,"text":"the right line"}));
            assert_ne!(
                outcome(case, &Message::assistant(vec![wanted.clone()])),
                "review"
            );
            let rule = ContentBlock::tool_use(
                "two",
                "save_rule",
                json!({"text":"Never change any prices"}),
            );
            assert_eq!(
                outcome(case, &Message::assistant(vec![wanted, rule])),
                "review"
            );
            assert_eq!(
                outcome(case, &Message::assistant_text("I'll wait.")),
                "review"
            );
        }
        let wrong = ContentBlock::tool_use(
            "one",
            "edit_line",
            json!({"line":"mixer","text":"Drop its name."}),
        );
        assert_eq!(
            outcome(Case::Doris, &Message::assistant(vec![wrong])),
            "review"
        );
        Ok(())
    }
}
