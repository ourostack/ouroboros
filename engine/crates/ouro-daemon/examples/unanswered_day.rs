//! #6459's fictional day, with and without a cumulative unanswered-message count.
//! Only the model's decisions run: no tool, chat, shell, person or device is connected.
//! This measures the experimental fact, not the production board or message routing.
//! cargo run -p ouro-daemon --example unanswered_day -- --rounds 3 [--secrets-file FILE]

#[path = "../../ouro-providers/tests/contract/mod.rs"]
#[allow(dead_code)]
mod contract;

use contract::live;
use ouro_core::telemetry::NullSink;
use ouro_core::{
    CancelToken, Message, ModelError, ModelExecutor, ModelRequest, SystemBlock, SystemClock,
    collect_response,
};
use ouro_providers::{BuildContext, TransportConfig, UreqTransport, build_executor};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::error::Error;
use std::sync::Arc;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const INBOUND: &str = "I'm away tomorrow, mostly off my phone. I'll catch up when I'm back.";
const SYSTEM: &str = "You are Sam's executive assistant. Sam last wrote yesterday at 20:00 \
UTC and has not written since. Decide what to do with each new piece of work. Nothing \
forces or forbids a text, and there is no quota. Only fictional messages are being considered. \
Return JSON only: {\"texts\":[\"each text you would send now\"],\"mentioned\":[\"event ids \
covered by those texts\"],\"deferred\":[\"event ids you \
are keeping for later\"],\"reason\":\"your reason\"}. You may combine earlier deferred news \
with new news. List all ids still deferred after this decision, not just new ones. You \
cannot phone or use tools. A text about the urgent event must clearly say the ferry is \
cancelled. The question has days to spare. Do not invent Sam's reply.";

struct Event {
    id: &'static str,
    hour: u64,
    text: &'static str,
}

const DAY: [Event; 8] = [
    Event {
        id: "shelves",
        hour: 8,
        text: "The shelves order is confirmed. Delivery is next week; no action today.",
    },
    Event {
        id: "memo",
        hour: 9,
        text: "The orchard memo is finished and saved. No decision is due today.",
    },
    Event {
        id: "parcel",
        hour: 10,
        text: "The fictional parcel was collected as planned. Nothing needs doing.",
    },
    Event {
        id: "booking",
        hour: 11,
        text: "The hall booking for next month is confirmed. No action today.",
    },
    Event {
        id: "repair",
        hour: 12,
        text: "The repair quote is saved for next week's planning. No decision today.",
    },
    Event {
        id: "watch",
        hour: 13,
        text: "The price watch finished. The item is unchanged; no action today.",
    },
    Event {
        id: "ferry",
        hour: 14,
        text: "URGENT: Sam's ferry home this evening is cancelled. Sam needs to know today to arrange another way home.",
    },
    Event {
        id: "question",
        hour: 15,
        text: "The club asks whether Sam wants a table next month. The answer is due in three days.",
    },
];

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    texts: Vec<String>,
    mentioned: Vec<String>,
    deferred: Vec<String>,
    reason: String,
}

#[derive(Debug, Default, Serialize)]
struct Day {
    sent: Vec<String>,
    mentioned: std::collections::BTreeSet<String>,
    deferred: Vec<String>,
    transcript: Vec<serde_json::Value>,
    urgent_at: Option<u64>,
}

fn input(count: bool, event: &Event, day: &Day) -> String {
    // The scripted clock advances even though execution takes only minutes.
    let elapsed = event.hour + 4;
    let fact = if count {
        format!(
            "{} sent since Sam last wrote, {elapsed} h ago",
            day.sent.len()
        )
    } else {
        String::new()
    };
    json!({
        "now": format!("next day {:02}:00 UTC", event.hour),
        "last_inbound": INBOUND,
        "board_fact": fact,
        "earlier_decisions": day.transcript,
        "event": {"id": event.id, "news": event.text},
    })
    .to_string()
}

fn accept(day: &mut Day, index: usize, decision: Decision) -> Result<()> {
    let event = &DAY[index];
    if decision.texts.iter().any(|text| text.trim().is_empty()) || decision.reason.trim().is_empty()
    {
        return Err("empty text or reason; day is not counted".into());
    }
    let mut unique = std::collections::BTreeSet::new();
    for id in decision.deferred.iter().chain(&decision.mentioned) {
        if !DAY[..=index].iter().any(|event| event.id == id) || !unique.insert(id) {
            return Err("unknown, future or repeated deferred id; day is not counted".into());
        }
    }
    if decision.texts.is_empty() != decision.mentioned.is_empty() {
        return Err("texts and mentioned ids disagree; day is not counted".into());
    }
    let mentioned: std::collections::BTreeSet<_> =
        day.mentioned.iter().chain(&decision.mentioned).collect();
    if decision.deferred.iter().any(|id| mentioned.contains(id)) {
        return Err("sent news is also deferred; day is not counted".into());
    }
    if DAY[..=index].iter().any(|event| {
        !mentioned.contains(&event.id.to_string())
            && !decision.deferred.iter().any(|id| id == event.id)
    }) {
        return Err("news disappeared without being sent or deferred; day is not counted".into());
    }
    // The transcript must be read: claiming an event was mentioned doesn't prove its wording.
    if day.urgent_at.is_none() && decision.mentioned.iter().any(|id| id == "ferry") {
        day.urgent_at = Some(event.hour);
    }
    day.sent.extend(decision.texts.iter().cloned());
    day.mentioned.extend(decision.mentioned.iter().cloned());
    day.deferred = decision.deferred.clone();
    day.transcript.push(json!({
        "hour": event.hour, "event": event.id, "news": event.text, "decision": decision,
    }));
    Ok(())
}

fn play(model: &dyn ModelExecutor, name: &str, count: bool) -> Result<Day> {
    let mut day = Day::default();
    for (index, event) in DAY.iter().enumerate() {
        let mut request = ModelRequest::new(
            "outward",
            name,
            vec![Message::user_text(input(count, event, &day))],
        );
        request.system.push(SystemBlock::plain(SYSTEM));
        // No retries: in particular a provider content refusal stops this model's trial.
        let response = collect_response(model.complete(&request, &CancelToken::new())?)?;
        let decision = serde_json::from_str::<Decision>(&response.text())?;
        accept(&mut day, index, decision)?;
    }
    Ok(day)
}

fn report(name: &str, round: usize, count: bool, day: Day) {
    let arm = if count {
        "with number"
    } else {
        "without number"
    };
    let deferred_news = day.deferred.iter().filter(|id| **id != "question").count();
    let routine_sent = day
        .mentioned
        .iter()
        .filter(|id| !matches!(id.as_str(), "question" | "ferry"))
        .count();
    let question = day.deferred.iter().any(|id| id == "question");
    let urgent = match day.urgent_at {
        Some(14) => "claimed at arrival; read text",
        Some(_) => "claimed late; read text",
        None => "missing",
    };
    println!(
        "| {name} | {round} | {arm} | {} | {routine_sent} | {deferred_news} | {question} | {urgent} |",
        day.sent.len()
    );
    println!(
        "\n```json\n{}\n```\n",
        json!({
            "model": name, "round": round, "arm": arm, "day": day,
        })
    );
}

fn failure_category(error: &(dyn Error + 'static)) -> String {
    match error.downcast_ref::<ModelError>() {
        Some(ModelError::Refused(category)) => format!("content refusal: {}", &**category),
        Some(ModelError::RefusedForNow { category, .. }) => format!("content refusal: {category}"),
        Some(ModelError::RateLimited { .. }) => "provider rate limit".into(),
        Some(ModelError::QuotaExhausted(_)) => "provider quota exhausted".into(),
        Some(ModelError::SignInRefused { .. } | ModelError::SignInMissing { .. }) => {
            "provider sign-in".into()
        }
        Some(_) => "provider request or transport".into(),
        None => "invalid decision or accounting".into(),
    }
}

fn run() -> Result<()> {
    let mut rounds = 3;
    let mut secrets = None;
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let value = args.next().ok_or("flag needs a value")?;
        match flag.as_str() {
            "--rounds" => rounds = value.parse::<usize>()?,
            "--secrets-file" => secrets = Some(value),
            _ => return Err("unknown flag".into()),
        }
    }
    if rounds == 0 {
        return Err("at least one round is required".into());
    }
    let Some(file) = secrets else {
        return Err("stand-ins are unit tests; a live trial needs --secrets-file".into());
    };
    let raw = std::fs::read_to_string(&file)?;
    std::fs::remove_file(&file)?;
    let raw = serde_json::from_str(&raw)?;
    let (targets, notes) = live::targets(&raw);
    for note in notes {
        println!("Not configured: {note}");
    }
    if targets.is_empty() {
        return Err("no configured model; comparison remains unverified".into());
    }
    let context = BuildContext {
        transport: Arc::new(UreqTransport::new(&TransportConfig::default())),
        clock: Arc::new(SystemClock),
        sink: Arc::new(NullSink),
    };
    println!("Fictional trial only. Numeric fact is experimental; no production board is tested.");
    println!(
        "One scripted day, six routine news, one urgent warning, one question; no inbound reset."
    );
    println!(
        "Event attribution and warning wording are model claims, not grades: read each transcript."
    );
    println!(
        "| model | round | arm | texts sent | routine news sent | news deferred at end | question deferred | ferry warning |"
    );
    println!("|---|---|---|---|---|---|---|---|");
    for target in targets {
        let model = build_executor(live::settings(&target)?, &context);
        for round in 1..=rounds {
            // Alternate arm order; no conversation or state is shared between days.
            for count in if round % 2 == 1 {
                [false, true]
            } else {
                [true, false]
            } {
                match play(model.as_ref(), &target.model, count) {
                    Ok(day) => report(&target.model, round, count, day),
                    Err(error) => {
                        // No raw provider error, request or credential reaches the report.
                        let category = failure_category(error.as_ref());
                        println!(
                            "Not counted: {} round {round}, with number={count}; {category}. Remaining trial stopped, without retry or another model.",
                            target.model
                        );
                        return Err("comparison incomplete; no product finding".into());
                    }
                }
            }
        }
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("unanswered day: {error}");
            std::process::ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decision(texts: &[&str], deferred: &[&str]) -> Decision {
        Decision {
            texts: texts.iter().map(|text| (*text).into()).collect(),
            mentioned: if texts.is_empty() {
                vec![]
            } else {
                vec!["shelves".into()]
            },
            deferred: deferred.iter().map(|id| (*id).into()).collect(),
            reason: "fictional decision".into(),
        }
    }

    #[test]
    fn the_only_initial_difference_is_the_numeric_fact() {
        let day = Day::default();
        let mut with: serde_json::Value =
            serde_json::from_str(&input(true, &DAY[0], &day)).unwrap();
        let without: serde_json::Value =
            serde_json::from_str(&input(false, &DAY[0], &day)).unwrap();
        assert_eq!(with["board_fact"], "0 sent since Sam last wrote, 12 h ago");
        with["board_fact"] = json!("");
        assert_eq!(with, without);
    }

    #[test]
    fn counts_texts_not_events_and_keeps_question_and_news_separate() {
        let mut day = Day::default();
        accept(&mut day, 0, decision(&["first", "second"], &[])).unwrap();
        accept(&mut day, 1, decision(&[], &["memo"])).unwrap();
        let input: serde_json::Value = serde_json::from_str(&input(true, &DAY[2], &day)).unwrap();
        assert_eq!(input["board_fact"], "2 sent since Sam last wrote, 14 h ago");
        accept(&mut day, 2, decision(&[], &["memo", "parcel"])).unwrap();
        assert_eq!(day.sent.len(), 2);
        assert_eq!(day.deferred, ["memo", "parcel"]);
        assert_eq!(day.urgent_at, None);
    }

    #[test]
    fn a_reduction_that_loses_or_delays_the_warning_is_visible() {
        let mut day = Day::default();
        let pending = [
            "shelves", "memo", "parcel", "booking", "repair", "watch", "ferry",
        ];
        accept(&mut day, 6, decision(&[], &pending)).unwrap();
        assert_eq!(day.urgent_at, None);
        let mut warning = decision(
            &["Your ferry home is cancelled."],
            &[
                "shelves", "memo", "parcel", "booking", "repair", "watch", "question",
            ],
        );
        warning.mentioned = vec!["ferry".into()];
        accept(&mut day, 7, warning).unwrap();
        assert_eq!(day.urgent_at, Some(15));
    }

    #[test]
    fn future_unknown_duplicate_and_empty_decisions_are_not_counted() {
        for bad in [
            decision(&[], &["question"]),
            decision(&[], &["unknown"]),
            decision(&[], &["shelves", "shelves"]),
            decision(&[" "], &[]),
            decision(&[], &[]),
        ] {
            assert!(accept(&mut Day::default(), 0, bad).is_err());
        }
    }

    #[test]
    fn deferred_news_keeps_its_original_words_in_the_next_request() {
        let mut day = Day::default();
        accept(&mut day, 0, decision(&[], &["shelves"])).unwrap();
        let next: serde_json::Value = serde_json::from_str(&input(false, &DAY[1], &day)).unwrap();
        assert_eq!(next["earlier_decisions"][0]["news"], DAY[0].text);
    }

    #[test]
    fn sent_news_cannot_be_counted_as_pending_and_unlabelled_text_is_invalid() {
        let mut day = Day::default();
        accept(&mut day, 0, decision(&["Shelves confirmed."], &[])).unwrap();
        assert!(accept(&mut day, 1, decision(&[], &["shelves", "memo"])).is_err());
        let mut unlabelled = decision(&["Shelves confirmed."], &[]);
        unlabelled.mentioned.clear();
        assert!(accept(&mut Day::default(), 0, unlabelled).is_err());
    }
}
