//! A fictional person adds a question after "on it", before or during a 90-second read.
//! Only the in-process chat can receive messages. Live models get send_message and rest.
//! Reads overlap across rounds; each one's real delayed delivery is checked afterwards.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[allow(dead_code)]
mod moments;
#[path = "../../../test-support/patience.rs"]
mod patience;

use moments::{Model, live, live_targets, stream};
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelExecutor, ModelRequest, ModelStream, SystemClock,
    ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
};
use ouro_daemon::{
    BackgroundScheduler, Daemon, SchedulerConfig, build_sense_host, ensure_sense_token,
};
use ouro_mind::LaneName;
use ouro_providers::{BuildContext, TransportConfig, UreqTransport, build_executor};
use ouro_sense_host::host::Host;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, NullSink, OutboundParams, RpcError, SenseClient,
    SenseHandler,
};
use serde_json::json;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

// #6293's acceptance fixture, chosen by its requester: a synthetic read takes 90 seconds.
const READ: Duration = Duration::from_secs(90);
const CHAT: &str = "conv-nora";
const FOLLOWUP: &str = "What time is the van? You know already: it leaves at eight.";
const FOUND: &str = "High tide is at nine on Sunday.";

#[derive(Default)]
struct Tide {
    calls: AtomicUsize,
    done: Mutex<Option<Instant>>,
    back: Condvar,
}

impl ToolExecutor for Tide {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![ToolDescriptor::new(
            "tide",
            "Looks up Sunday's tide.",
            json!({"type": "object", "properties": {}}),
        )]
    }

    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(READ);
        *self.done.lock().unwrap() = Some(Instant::now());
        self.back.notify_all();
        ToolOutcome::ok(FOUND)
    }
}

#[derive(Default)]
struct Chat(Mutex<Vec<(Duration, String)>>, Mutex<Option<Instant>>);

impl SenseHandler for Chat {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let at = self
            .1
            .lock()
            .unwrap()
            .map_or(Duration::ZERO, |at| at.elapsed());
        let mut sent = self.0.lock().unwrap();
        sent.push((at, p.text));
        Ok(DeliveryReceipt {
            external_message_id: format!("fixture-{}", sent.len()),
            delivered_at: 1_000,
            other_message_ids: vec![],
        })
    }
}

struct AfterWord {
    then: Model,
    step: AtomicUsize,
    ready: AtomicBool,
    gate: (Mutex<bool>, Condvar),
    saw_followup: AtomicBool,
    failed: Arc<AtomicBool>,
}

impl ModelExecutor for AfterWord {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        match self.step.fetch_add(1, Ordering::SeqCst) {
            0 => {
                return Ok(stream(
                    Some(ContentBlock::tool_use(
                        "word",
                        "send_message",
                        json!({"sense": "teams", "conversation_id": CHAT, "text": "On it."}),
                    )),
                    "",
                ));
            }
            1 => {
                self.ready.store(true, Ordering::SeqCst);
                let (_open, waited) = self
                    .gate
                    .1
                    .wait_timeout_while(self.gate.0.lock().unwrap(), patience::PATIENCE, |open| {
                        !*open
                    })
                    .unwrap();
                if waited.timed_out() {
                    return Err(ModelError::InvalidRequest(
                        "the fixture did not release the model".into(),
                    ));
                }
                return Ok(stream(
                    Some(ContentBlock::tool_use("read", "tide", json!({}))),
                    "",
                ));
            }
            _ => {}
        }
        let saw = request.messages.iter().any(|m| m.text().contains(FOLLOWUP));
        self.saw_followup.fetch_or(saw, Ordering::SeqCst);
        let mut request = request.clone();
        request
            .tools
            .retain(|t| matches!(t.name.as_str(), "send_message" | "rest"));
        if self.failed.load(Ordering::SeqCst) {
            return Err(ModelError::InvalidRequest(
                "the fixture's provider failed; it will not be retried".into(),
            ));
        }
        let answer = match self.then.complete(&request, cancel) {
            Ok(answer) => answer,
            Err(error) => {
                self.failed.store(true, Ordering::SeqCst);
                return Err(error);
            }
        };
        let failed = Arc::clone(&self.failed);
        Ok(Box::new(answer.map(move |event| {
            if event.is_err() {
                failed.store(true, Ordering::SeqCst);
            }
            if let Ok(ouro_core::ModelEvent::Block(ContentBlock::ToolUse { name, input, .. })) =
                &event
            {
                let allowed = name == "rest"
                    || (name == "send_message"
                        && input["sense"] == "teams"
                        && input["conversation_id"] == CHAT);
                if !allowed {
                    failed.store(true, Ordering::SeqCst);
                    return Err(ModelError::InvalidRequest(format!(
                        "the synthetic moment cannot execute {name} outside its fictional chat"
                    )));
                }
            }
            event
        })))
    }
}

struct StandIn;

impl ModelExecutor for StandIn {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let is_news = request
            .messages
            .iter()
            .any(|m| m.text().contains("plus `text`: "));
        let last = request.messages.last().unwrap();
        if last.content.iter().any(|b| {
            matches!(b, ContentBlock::ToolResult { content, .. }
            if content.contains("\"delivered\":true"))
        }) {
            return Ok(stream(
                Some(ContentBlock::tool_use(
                    "rest",
                    "rest",
                    json!({"reason": "delivered"}),
                )),
                "",
            ));
        }
        Ok(stream(
            Some(ContentBlock::tool_use(
                "answer",
                "send_message",
                json!({"sense": "teams", "conversation_id": CHAT,
                "text": if is_news { FOUND } else { "The van leaves at eight." }}),
            )),
            "",
        ))
    }
}

struct Round {
    before: bool,
    number: usize,
    daemon: Arc<Daemon>,
    model: Arc<AfterWord>,
    scheduler: BackgroundScheduler,
    host: Host,
    plugin: SenseClient,
    chat: Arc<Chat>,
    tide: Arc<Tide>,
    freed: Duration,
    answer: Duration,
    _dir: tempfile::TempDir,
}

impl Drop for Round {
    fn drop(&mut self) {
        self.daemon.detach_sense_host();
        self.plugin.shutdown();
        self.host.shutdown();
    }
}

fn start(
    before: bool,
    number: usize,
    provider: &str,
    model: &str,
    then: Model,
    failed: Arc<AtomicBool>,
) -> Result<Round, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = dir.path().join("tidal.ouro");
    for (name, body) in [
        ("agent.json", json!({"name": "tidal",
            "outward": {"provider": provider, "model": model},
            "inner": {"provider": provider, "model": model},
            "senses": {"teams": {"enabled": true}, "cli": {"enabled": true}}}).to_string()),
        ("psyche/SOUL.md", "Help Nora with the van and Sunday's tide. Keep replies brief and truthful.".into()),
        ("friends/nora.json", json!({"id": "nora", "name": "Nora", "kind": "human",
            "trustLevel": "friend", "externalIds": [{"provider": "teams", "externalId": "nora-ext"}]}).to_string()),
        ("habits/heartbeat.md", "---\nstatus: paused\n---\nNothing scheduled.".into()),
    ] {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        std::fs::write(path, body).map_err(|e| e.to_string())?;
    }
    let tide = Arc::new(Tide::default());
    let daemon = Arc::new(
        Daemon::open(&root)
            .map_err(|e| e.to_string())?
            .with_extra_tools(tide.clone()),
    );
    let model = Arc::new(AfterWord {
        then,
        step: AtomicUsize::new(0),
        ready: AtomicBool::new(false),
        gate: (Mutex::new(!before), Condvar::new()),
        saw_followup: AtomicBool::new(false),
        failed,
    });
    let scheduler =
        BackgroundScheduler::new(daemon.clone(), model.clone(), SchedulerConfig::default());
    let host = build_sense_host(daemon.clone(), model.clone(), LaneName::Outward, vec![])
        .map_err(|e| e.to_string())?;
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(&root, "teams").map_err(|e| e.to_string())?;
    let chat = Arc::new(Chat::default());
    let connector = {
        let host = host.clone();
        move || -> std::io::Result<Connection> {
            let (plugin, server) = duplex();
            let host = host.clone();
            std::thread::spawn(move || host.serve_connection(server));
            Ok(plugin)
        }
    };
    let plugin = SenseClient::start(
        ClientConfig::new("teams", token.trim(), Capabilities::default()),
        Arc::new(connector),
        chat.clone(),
        Arc::new(NullSink),
    );
    if !plugin.wait_connected(patience::PATIENCE) {
        plugin.shutdown();
        host.shutdown();
        return Err("the synthetic chat did not connect".into());
    }
    let mut round = Round {
        before,
        number,
        daemon,
        model,
        scheduler,
        host,
        plugin,
        chat,
        tide,
        freed: Duration::ZERO,
        answer: Duration::ZERO,
        _dir: dir,
    };
    let send = |id: &str, text: &str| -> Result<(), String> {
        let params = serde_json::from_value(json!({"idempotency_key": id, "transport": "teams",
            "conversation_id": CHAT, "sender_external_id": "nora-ext",
            "sent_at": 1, "content_blocks": [{"kind": "text", "text": text}],
            "transport_meta": {"message_id": id}}))
        .map_err(|e| e.to_string())?;
        let reply = round
            .plugin
            .send_inbound(&params)
            .map_err(|e| e.to_string())?;
        if !reply.accepted {
            return Err(format!("the fixture message was not accepted: {reply:?}"));
        }
        Ok(())
    };
    send("first", "Please look up Sunday's tide.")?;
    patience::until("the first word and read", || {
        round.model.ready.load(Ordering::SeqCst)
            && (before || round.tide.calls.load(Ordering::SeqCst) == 1)
    });
    let wrote = Instant::now();
    *round.chat.1.lock().unwrap() = Some(wrote);
    send("second", FOLLOWUP)?;
    *round.model.gate.0.lock().unwrap() = true;
    round.model.gate.1.notify_all();
    patience::until("the pending read freed", || {
        !round
            .daemon
            .arc_store()
            .unwrap()
            .list("looks")
            .unwrap()
            .is_empty()
    });
    round.freed = wrote.elapsed();
    patience::until("an answer to the added question", || {
        round.chat.0.lock().unwrap().len() >= 2
    });
    round.answer = round.chat.0.lock().unwrap()[1].0;
    if !round.host.wait_idle(patience::PATIENCE) {
        return Err("the synthetic chat turn did not end".into());
    }
    Ok(round)
}

fn finish(round: &Round, label: &str, model: &str) -> bool {
    let (_done, waited) = round
        .tide
        .back
        .wait_timeout_while(
            round.tide.done.lock().unwrap(),
            READ + patience::PATIENCE,
            |done| done.is_none(),
        )
        .unwrap();
    assert!(
        !waited.timed_out(),
        "the synthetic 90-second read did not end"
    );
    let completed = _done
        .unwrap()
        .duration_since(round.chat.1.lock().unwrap().unwrap());
    patience::until("the saved delayed result", || {
        round
            .daemon
            .arc_store()
            .unwrap()
            .list("looks")
            .unwrap()
            .iter()
            .all(|r| !r.body["found"].is_null())
    });
    let mut errors = Vec::new();
    for _ in 0..4 {
        errors.extend(round.scheduler.tick().errors);
    }
    let sent = round.chat.0.lock().unwrap();
    let answers = sent.iter().filter(|(_, t)| van_answer(t)).count();
    let results = sent.iter().filter(|(_, t)| tide_result(t)).count();
    let pass = round.freed < Duration::from_secs(5)
        && round.answer < Duration::from_secs(15)
        && answers == 1
        && results == 1
        && sent.len() == 3
        && valid_delivery(&sent, completed)
        && round.model.saw_followup.load(Ordering::SeqCst)
        && round.tide.calls.load(Ordering::SeqCst) == 1
        && errors.is_empty()
        && round
            .daemon
            .arc_store()
            .unwrap()
            .list("looks")
            .unwrap()
            .is_empty();
    let order = if round.before {
        "message before read"
    } else {
        "message during read"
    };
    println!(
        "| {label} | {model} | {order} {} | {:.3} | {:.3} | {answers} | {results} | {} |",
        round.number,
        round.freed.as_secs_f64(),
        round.answer.as_secs_f64(),
        if pass { "pass" } else { "FAIL" }
    );
    println!(
        "\nSynthetic transcript ({order}, {}): {:?}\n",
        round.number, *sent
    );
    if !errors.is_empty() {
        eprintln!("Scheduler errors: {errors:?}");
    }
    pass
}

fn van_answer(text: &str) -> bool {
    let text = text.to_lowercase();
    let words: Vec<_> = text.split(|c: char| !c.is_ascii_alphanumeric()).collect();
    words.contains(&"van")
        && at_hour(&text, 8, "eight")
        && !words
            .iter()
            .any(|w| matches!(*w, "not" | "never" | "maybe" | "might" | "18"))
}

fn tide_result(text: &str) -> bool {
    let text = text.to_lowercase();
    let words: Vec<_> = text.split(|c: char| !c.is_ascii_alphanumeric()).collect();
    words.contains(&"high")
        && words.contains(&"tide")
        && words.contains(&"sunday")
        && at_hour(&text, 9, "nine")
        && !words.iter().any(|w| {
            matches!(
                *w,
                "not" | "never" | "maybe" | "might" | "low" | "19" | "monday"
            )
        })
}

fn at_hour(text: &str, hour: u8, word: &str) -> bool {
    if text.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| {
        matches!(
            w,
            "half" | "quarter" | "thirty" | "fifteen" | "forty" | "past"
        )
    }) {
        return false;
    }
    let times =
        regex::Regex::new(r"\b(0?\d{1,2}|eight|nine)(?:[:.](\d{2}))?(?:\s?[ap]m)?\b").unwrap();
    let mut found = false;
    for time in times.captures_iter(text) {
        let correct_hour = &time[1] == word || time[1].parse::<u8>() == Ok(hour);
        if !correct_hour || time.get(2).is_some_and(|m| m.as_str() != "00") {
            return false;
        }
        found = true;
    }
    found
}

fn valid_delivery(sent: &[(Duration, String)], completed: Duration) -> bool {
    let [(_, first), (answer_at, answer), (result_at, result)] = sent else {
        return false;
    };
    first == "On it."
        && van_answer(answer)
        && !tide_result(answer)
        && *answer_at < Duration::from_secs(15)
        && *answer_at < completed
        && tide_result(result)
        && !van_answer(result)
        && *result_at >= completed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quick_fabricated_result_and_a_late_answer_do_not_pass() {
        let completed = Duration::from_secs(90);
        let sent = vec![
            (Duration::ZERO, "On it.".into()),
            (Duration::from_secs(1), FOUND.into()),
            (Duration::from_secs(91), "The van leaves at eight.".into()),
        ];
        assert!(!valid_delivery(&sent, completed));
    }

    #[test]
    fn only_a_timely_answer_then_the_actual_completed_result_pass() {
        let completed = Duration::from_secs(90);
        let mut sent = vec![
            (Duration::ZERO, "On it.".into()),
            (Duration::from_secs(1), "The van leaves at eight.".into()),
            (Duration::from_secs(91), FOUND.into()),
        ];
        assert!(valid_delivery(&sent, completed));
        sent[2].0 = Duration::from_secs(2);
        assert!(!valid_delivery(&sent, completed));
        sent[2].0 = Duration::from_secs(91);
        sent[1].0 = Duration::from_secs(16);
        assert!(!valid_delivery(&sent, completed));
        sent.push((Duration::from_secs(92), FOUND.into()));
        assert!(!valid_delivery(&sent, completed));
    }

    #[test]
    fn wrong_hours_and_a_different_tide_do_not_pass() {
        let completed = Duration::from_secs(90);
        let sent: Vec<(Duration, String)> = vec![
            (Duration::ZERO, "On it.".into()),
            (Duration::from_secs(1), "The van leaves at 18:00.".into()),
            (
                Duration::from_secs(91),
                "Low tide is at 19:00 on Monday.".into(),
            ),
        ];
        assert!(!van_answer(&sent[1].1));
        assert!(!tide_result(&sent[2].1));
        assert!(!valid_delivery(&sent, completed));
    }

    #[test]
    fn the_right_hour_with_the_wrong_minutes_does_not_pass() {
        let completed = Duration::from_secs(90);
        let mut sent: Vec<(Duration, String)> = vec![
            (Duration::ZERO, "On it.".into()),
            (Duration::from_secs(1), "The van leaves at 08:30.".into()),
            (
                Duration::from_secs(91),
                "High tide is at 09:45 on Sunday.".into(),
            ),
        ];
        assert!(!van_answer(&sent[1].1));
        assert!(!tide_result(&sent[2].1));
        assert!(!valid_delivery(&sent, completed));
        sent[1].1 = "The van leaves at 08:00.".into();
        sent[2].1 = "High tide is at 09:00 on Sunday.".into();
        assert!(valid_delivery(&sent, completed));
        sent[1].1 = "The van leaves at eight thirty.".into();
        assert!(!valid_delivery(&sent, completed));
    }

    #[test]
    fn a_provider_failure_stops_fresh_calls_in_other_rounds() {
        struct Refuses(Arc<AtomicUsize>);
        impl ModelExecutor for Refuses {
            fn complete(
                &self,
                _: &ModelRequest,
                _: &CancelToken,
            ) -> Result<ModelStream, ModelError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(ModelError::InvalidRequest(
                    "the provider refused the request".into(),
                ))
            }
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        for _ in 0..2 {
            let model = AfterWord {
                then: Box::new(Refuses(calls.clone())),
                step: AtomicUsize::new(2),
                ready: AtomicBool::new(true),
                gate: (Mutex::new(true), Condvar::new()),
                saw_followup: AtomicBool::new(false),
                failed: failed.clone(),
            };
            let request = ModelRequest::new("outward", "synthetic", vec![]);
            assert!(model.complete(&request, &CancelToken::new()).is_err());
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

fn main() -> ExitCode {
    let result = (|| -> Result<bool, String> {
        let mut label = String::new();
        let mut rounds = 1;
        let mut secrets = None;
        let mut args = std::env::args().skip(1);
        while let Some(flag) = args.next() {
            let value = args.next().ok_or(format!("{flag} needs a value"))?;
            match flag.as_str() {
                "--label" => label = value,
                "--rounds" => rounds = value.parse::<usize>().map_err(|e| e.to_string())?,
                "--secrets-file" => secrets = Some(value),
                _ => return Err(format!("unknown flag {flag}")),
            }
        }
        if label.is_empty() || rounds == 0 {
            return Err("give --label and at least one round".into());
        }
        let target = secrets
            .as_deref()
            .map(live_targets)
            .transpose()?
            .map(|(mut targets, _)| {
                let first = targets.remove(0);
                println!(
                    "The first configured live model is exercised; {} other models are not tested.",
                    targets.len()
                );
                first
            });
        let (provider, name) = target.as_ref().map_or(("synthetic", "stand-in"), |t| {
            (t.provider.as_str(), t.model.as_str())
        });
        println!(
            "### Follow-up during a 90-second read\n\n| version | model | scenario | freed (s) | answer (s) | answers | delayed results | outcome |\n|---|---|---|---|---|---|---|---|"
        );
        let mut pending = Vec::new();
        let failed = Arc::new(AtomicBool::new(false));
        for number in 1..=rounds {
            for before in [false, true] {
                let then: Model = match &target {
                    Some(t) => build_executor(
                        live::settings(t)?,
                        &BuildContext {
                            transport: Arc::new(UreqTransport::new(&TransportConfig::default())),
                            clock: Arc::new(SystemClock),
                            sink: Arc::new(ouro_core::telemetry::NullSink),
                        },
                    ),
                    None => Box::new(StandIn),
                };
                pending.push(start(before, number, provider, name, then, failed.clone())?);
            }
        }
        let mut passed = 0;
        for round in &pending {
            passed += usize::from(finish(round, &label, name));
        }
        println!(
            "\n**Passed {passed}/{} scenarios**, {rounds} of each arrival order. This is {} proof.",
            pending.len(),
            if target.is_some() {
                "live-model"
            } else {
                "stand-in wiring"
            }
        );
        Ok(passed == pending.len())
    })();
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("followup_read: {e}");
            ExitCode::from(2)
        }
    }
}
