//! Asks the real MiniMax five questions and gives it two small jobs with a tool, and reports
//! whether any of its private thinking or a written-out tool call reached an answer. Costs a cent
//! at most.
//!
//! ```text
//! MINIMAX_API_KEY=... cargo run -p ouro-providers --example minimax_check [-- <model>]
//! ```
//!
//! The model is MiniMax-M3 unless one is named. Prints one line per question, never the key or
//! the thinking. Exits 1 when a check failed, 2 without a key, 0 otherwise.

use ouro_core::exec::{
    CancelToken, ModelExecutor, ModelRequest, ModelResponse, StopReason, collect_response,
};
use ouro_core::message::{ContentBlock, Message, ToolDescriptor};
use ouro_providers::{
    OpenAiCompatConfig, OpenAiCompatibleProvider, TransportConfig, UreqTransport,
};
use serde_json::json;
use std::process::ExitCode;
use std::sync::Arc;

const QUESTIONS: [&str; 5] = [
    "What is 17 times 23? Answer with the number.",
    "Which is bigger, 9.11 or 9.9? One short sentence.",
    "Name three colours of the rainbow.",
    "A train leaves at 14:50 and takes 95 minutes. When does it arrive?",
    "Say good morning in French.",
];

/// What to ask, with what the tool then answers and a word the answer has to have.
const JOBS: [(&str, &str, &str); 2] = [
    (
        "How many parcels are at the depot? Look it up.",
        "depot: 42 parcels",
        "42",
    ),
    (
        "Is the workshop open today? Look it up.",
        "workshop: closed today, stocktaking",
        "closed",
    ),
];

struct Check {
    provider: OpenAiCompatibleProvider,
    model: String,
}

impl Check {
    /// One step, asked again once when it is blank or a call was written out, as a turn does.
    fn step(&self, messages: &[Message]) -> Result<ModelResponse, String> {
        let mut request = ModelRequest::new("check", &self.model, messages.to_vec());
        request.tools = vec![ToolDescriptor::new(
            "look_up",
            "Look up one place by name: what is there and whether it is open.",
            json!({"type": "object", "properties": {"place": {"type": "string"}}, "required": ["place"]}),
        )];
        let mut last = "";
        for _ in 0..2 {
            let reply = (self.provider)
                .complete(&request, &CancelToken::new())
                .and_then(collect_response)
                .map_err(|e| e.to_string())?;
            let calls = (reply.blocks.iter()).any(|b| matches!(b, ContentBlock::ToolUse { .. }));
            if reply.stop == StopReason::WroteCall {
                last = "it wrote its call out as text twice";
            } else if reply.text().trim().is_empty() && !calls {
                last = "it was blank twice";
            } else {
                return Ok(reply);
            }
        }
        Err(last.into())
    }

    fn question(&self, question: &str) -> Result<String, String> {
        let reply = self.step(&[Message::user_text(question)])?;
        clean(&reply)
    }

    fn job(&self, (question, result, word): (&str, &str, &str)) -> Result<String, String> {
        let mut messages = vec![Message::user_text(question)];
        for _ in 0..4 {
            let reply = self.step(&messages)?;
            let told = clean(&reply)?;
            let step = Message::assistant(reply.blocks);
            let results: Vec<ContentBlock> = (step.tool_uses().iter())
                .map(|(id, ..)| ContentBlock::tool_result(*id, result, false))
                .collect();
            if results.is_empty() {
                let used = messages.len() > 1;
                return match (used, told.contains(word)) {
                    (true, true) => Ok(told),
                    (true, false) => Err(format!("the answer has no {word:?}: {told}")),
                    (false, _) => Err(format!("it never called the tool: {told}")),
                };
            }
            // Its thinking goes back with the step, so this also shows MiniMax takes it.
            messages.extend([step, Message::user(results)]);
        }
        Err("it was still calling the tool after four steps".into())
    }
}

/// The reply in a few words, or what in it nobody should read.
fn clean(reply: &ModelResponse) -> Result<String, String> {
    let text = reply.text();
    for mark in ["<think", "</think", "]<]minimax", "<minimax:", "<invoke "] {
        if text.contains(mark) {
            return Err(format!("{mark:?} is in the answer"));
        }
    }
    let thought: usize = (reply.blocks.iter())
        .filter_map(|b| match b {
            ContentBlock::Thinking { thinking, .. } => Some(thinking.chars().count()),
            _ => None,
        })
        .sum();
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let short: String = line.chars().take(200).collect();
    Ok(format!(
        "{short} [{thought} characters of thinking kept apart]"
    ))
}

fn main() -> ExitCode {
    let Some(key) = std::env::var("MINIMAX_API_KEY")
        .ok()
        .filter(|key| !key.is_empty())
    else {
        eprintln!("minimax check: set MINIMAX_API_KEY");
        return ExitCode::from(2);
    };
    let transport = Arc::new(UreqTransport::new(&TransportConfig::default()));
    let config = OpenAiCompatConfig::minimax(&key, None);
    let check = Check {
        provider: OpenAiCompatibleProvider::new(config, transport),
        model: match std::env::args().nth(1) {
            Some(model) => model,
            None => "MiniMax-M3".into(),
        },
    };
    let asked = QUESTIONS.iter().map(|q| (*q, check.question(q)));
    let done = JOBS.iter().map(|job| (job.0, check.job(*job)));
    let mut failed = 0;
    for (question, outcome) in asked.chain(done) {
        match outcome {
            Ok(answer) => println!("ok    {question}\n      {answer}"),
            Err(why) => {
                failed += 1;
                println!("FAIL  {question}\n      {why}");
            }
        }
    }
    println!("{} of 7 passed on {}", 7 - failed, check.model);
    ExitCode::from(u8::from(failed > 0))
}
