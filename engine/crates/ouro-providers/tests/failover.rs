use crate::common::*;
use ouro_core::exec::{
    Alive, AnsweredBy, BackupTeller, CancelToken, ManualClock, ModelError, ModelEvent,
    ModelExecutor, ModelRequest, ModelStream, OnBackup, Reached, SeqRng, StandIn, StopReason,
};
use ouro_core::message::ContentBlock;
use ouro_core::telemetry::{Level, MemorySink};
use ouro_providers::{
    AnthropicConfig, AnthropicProvider, CopilotConfig, CopilotProvider, FailoverChain,
    FailoverEntry, FakeResponse, FakeTransport, OpenAiCompatConfig, OpenAiCompatibleProvider,
    RecordingSleeper, RetryPolicy, RetryingExecutor, map_http_error,
};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

type Outcome = Result<Vec<Result<ModelEvent, ModelError>>, ModelError>;

/// Executor that replays scripted outcomes and records the model each call asked for.
struct Scripted {
    outcomes: Mutex<VecDeque<Outcome>>,
    models: Mutex<Vec<String>>,
    /// The text of every message of its newest request, in order.
    heard: Mutex<Vec<String>>,
}

impl Scripted {
    fn new(outcomes: Vec<Outcome>) -> Arc<Self> {
        Arc::new(Self {
            outcomes: Mutex::new(outcomes.into()),
            models: Mutex::new(Vec::new()),
            heard: Mutex::default(),
        })
    }

    fn ok(text: &str) -> Outcome {
        Ok(vec![
            Ok(ModelEvent::TextDelta(text.into())),
            Ok(ModelEvent::Stop(StopReason::EndTurn)),
        ])
    }

    fn calls(&self) -> usize {
        self.models.lock().unwrap().len()
    }
}

impl ModelExecutor for Scripted {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        self.models.lock().unwrap().push(request.model.clone());
        *self.heard.lock().unwrap() = request.messages.iter().map(|m| m.text()).collect();
        let next = self
            .outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(ModelError::Unavailable("script exhausted".into())));
        next.map(|events| Box::new(events.into_iter()) as ModelStream)
    }
}

fn chain(entries: Vec<FailoverEntry>) -> (FailoverChain, Arc<MemorySink>) {
    let sink = Arc::new(MemorySink::default());
    let c = FailoverChain::new(
        "outward",
        entries,
        sink.clone(),
        Arc::new(ManualClock::new(77)),
    )
    .unwrap();
    (c, sink)
}

fn entry(provider: &str, model: &str, exec: &Arc<Scripted>) -> FailoverEntry {
    FailoverEntry::new("outward", provider, model, exec.clone())
}

#[test]
fn outage_fails_over_logs_and_records_transition() {
    let a = Scripted::new(vec![Err(ModelError::Unavailable("503".into()))]);
    let b = Scripted::new(vec![Scripted::ok("from b")]);
    let (c, sink) = chain(vec![
        entry("copilot", "gpt-5", &a),
        entry("anthropic", "claude-x", &b),
    ]);
    let ev = events(&c, &req("ignored-model"));
    assert_eq!(text_of(&ev), "from b");
    assert_eq!(a.models.lock().unwrap().as_slice(), ["gpt-5"]);
    assert_eq!(b.models.lock().unwrap().as_slice(), ["claude-x"]);

    let t = c.transitions();
    assert_eq!(t.len(), 1);
    assert_eq!(t[0].from_provider, "copilot");
    assert_eq!(t[0].to_provider.as_deref(), Some("anthropic"));
    assert_eq!(t[0].at_ms, 77);
    assert!(t[0].describe().contains("switched to anthropic/claude-x"));
    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].name, "provider_failover");
    assert_eq!(events[0].level, Level::Warn);
    assert_eq!(events[0].attrs["lane"], json!("outward"));
    assert_eq!(events[0].attrs["to_model"], json!("claude-x"));
    assert_eq!(c.take_transitions().len(), 1);
    assert!(c.transitions().is_empty());
}

#[test]
fn every_outage_class_triggers_failover() {
    for err in [
        ModelError::RateLimited {
            retry_after_ms: None,
        },
        ModelError::QuotaExhausted("out".into()),
        ModelError::Unavailable("x".into()),
    ] {
        let a = Scripted::new(vec![Err(err)]);
        let b = Scripted::new(vec![Scripted::ok("b")]);
        let (c, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
        assert_eq!(text_of(&events(&c, &req("x"))), "b");
    }
}

#[test]
fn a_rate_limited_copilot_listing_lets_the_next_configured_model_answer() {
    let limited = ModelError::RateLimited {
        retry_after_ms: Some(1_000),
    };
    let primary = Scripted::new(vec![Err(limited.clone()), Err(limited.clone())]);
    let transport = Arc::new(FakeTransport::new());
    transport
        .route(
            "/models",
            FakeResponse::new(429, "busy").with_header("retry-after", "7"),
        )
        .route(
            "/chat/completions",
            FakeResponse::new(400, ENDPOINT_REFUSAL),
        );
    let copilot = Arc::new(CopilotProvider::new(
        CopilotConfig::new("test-key"),
        transport.clone(),
        Arc::new(ManualClock::new(0)),
    ));
    let backup = Scripted::new(vec![
        Scripted::ok("from the next model"),
        Err(limited.clone()),
    ]);
    let (c, _) = chain(vec![
        entry("github-copilot", "claude-opus-5.6", &primary),
        FailoverEntry::new("outward", "github-copilot", "gpt-6.1-sol", copilot),
        entry("github-copilot", "claude-sonnet-5.5", &backup),
    ]);
    assert_eq!(
        text_of(&events(&c, &req("claude-opus-5.6"))),
        "from the next model"
    );
    assert_eq!(transport.request_count(), 1);
    assert!(transport.requests()[0].url.ends_with("/models"));
    let moved = c.transitions();
    assert_eq!(moved.len(), 2);
    assert_eq!(
        moved[1].reason,
        ModelError::RateLimited {
            retry_after_ms: Some(7_000)
        }
        .to_string()
    );
    // When all three are busy, the caller gets the shortest wait, not a made-up answer.
    assert_eq!(fail(&c, &req("claude-opus-5.6")), limited);
    assert_eq!(backup.calls(), 2);
    assert_eq!(transport.request_count(), 1);
}

const ENDPOINT_REFUSAL: &str =
    r#"model "gpt-6.1-sol" is not accessible via the /chat/completions endpoint"#;

#[test]
fn non_outage_errors_never_fail_over() {
    let refused = map_http_error(400, &[], ENDPOINT_REFUSAL);
    assert!(matches!(&refused, ModelError::InvalidRequest(_)));
    for err in [
        ModelError::Invalid("bad".into()),
        ModelError::ContextOverflow("big".into()),
        refused,
        ModelError::Cancelled,
    ] {
        let a = Scripted::new(vec![Err(err.clone())]);
        let b = Scripted::new(vec![Scripted::ok("b")]);
        let (c, sink) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
        assert_eq!(fail(&c, &req("x")), err);
        assert_eq!(b.calls(), 0);
        assert!(c.transitions().is_empty() && sink.events().is_empty());
    }
}

#[test]
fn a_model_the_provider_does_not_offer_fails_over_to_the_next_entry() {
    let unoffered =
        ModelError::UnsupportedModel("HTTP 400: The requested model is not supported.".into());
    let a = Scripted::new(vec![Err(unoffered.clone())]);
    let b = Scripted::new(vec![Scripted::ok("from b")]);
    let (c, sink) = chain(vec![
        entry("github-copilot", "gemini-4-neon", &a),
        entry("github-copilot", "gpt-5", &b),
    ]);
    assert_eq!(text_of(&events(&c, &req("x"))), "from b");
    assert_eq!(b.models.lock().unwrap().as_slice(), ["gpt-5"]);
    let t = c.transitions();
    assert_eq!(t.len(), 1);
    assert_eq!(t[0].reason, unoffered.to_string());
    assert_eq!(sink.events()[0].name, "provider_failover");

    // With nothing left to try, the caller hears the provider's own refusal.
    let a = Scripted::new(vec![Err(unoffered.clone())]);
    let (c, _) = chain(vec![entry("github-copilot", "gemini-4-neon", &a)]);
    assert_eq!(fail(&c, &req("x")), unoffered);
}

#[test]
fn in_stream_outage_before_first_event_fails_over() {
    let a = Scripted::new(vec![Ok(vec![Err(ModelError::Unavailable(
        "overloaded".into(),
    ))])]);
    let b = Scripted::new(vec![Scripted::ok("b")]);
    let (c, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
    assert_eq!(text_of(&events(&c, &req("x"))), "b");
    assert_eq!(c.transitions().len(), 1);
}

/// The answer names the older model, so nobody else gives it, and its outage is told as one.
#[test]
fn a_blocked_turns_older_model_is_not_replaced_by_the_next_provider() {
    let down = || Err(ModelError::QuotaExhausted("spent".into()));
    let a = Scripted::new(vec![down()]);
    let b = Scripted::new(vec![Scripted::ok("b")]);
    let (c, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
    let mut request = req("x");
    request.fallback = Some(ouro_core::ModelFallback {
        from: "m1".into(),
        to: "m0".into(),
        answered: false,
        backup_outage: None,
    });
    assert!(matches!(fail(&c, &request), ModelError::QuotaExhausted(_)));
    assert_eq!((a.calls(), b.calls()), (1, 0));
    let moves = c.transitions();
    assert_eq!(moves.len(), 1);
    assert!(moves[0].to_model.is_none(), "{moves:?}");

    // One passed over before it doesn't stand in for its outage either.
    let (a, b) = (Scripted::new(vec![]), Scripted::new(vec![spent_until()]));
    let (c, _) = chain(vec![entry("a", "m2", &a), entry("b", "m1", &b)]);
    let told = fail(&c, &request);
    assert!(matches!(told, ModelError::QuotaExhausted(_)), "{told:?}");
    assert_eq!((a.calls(), b.calls()), (0, 1));
}

/// A spent quota whose answer says when to ask again.
fn spent_until() -> Result<Vec<Result<ModelEvent, ModelError>>, ModelError> {
    let headers = [("retry-after".to_string(), "60".to_string())];
    Err(ouro_providers::map_http_error(402, &headers, "{}"))
}

/// Words the note as who is out, and keeps what it is told of the answers.
#[derive(Default)]
struct Teller(Mutex<Vec<(String, AnsweredBy)>>);

impl OnBackup for Teller {
    fn standing_in(&self, stand_in: &StandIn) -> Option<String> {
        let out: Vec<&str> = stand_in.out.iter().map(|(name, _)| name.as_str()).collect();
        Some(format!("<{} for {}>", stand_in.backup, out.join(",")))
    }

    fn answered(&self, main: &str, by: AnsweredBy) {
        self.0.lock().unwrap().push((main.to_string(), by));
    }

    fn answer_ended(&self, _: Reached) {}
}

/// The main model stops partway, the first backup's account has lost Copilot, the second finishes.
#[test]
fn a_backup_that_takes_over_mid_answer_is_told_and_only_a_whole_answer_counts() {
    let a = Scripted::new(vec![Ok(vec![
        Ok(ModelEvent::TextDelta("Hel".into())),
        Err(ModelError::Unavailable("cut".into())),
    ])]);
    let no_access = map_http_error(403, &[], "unauthorized: not licensed to use Copilot\n");
    assert!(matches!(no_access, ModelError::Invalid(_)));
    let b = Scripted::new(vec![Err(no_access)]);
    let c = Scripted::new(vec![Scripted::ok("lo")]);
    let (chain, _) = chain(vec![
        entry("a", "m1", &a),
        entry("b", "m2", &b),
        entry("c", "m3", &c),
    ]);
    let teller = Arc::new(Teller::default());
    let mut request = req("m1");
    request.on_backup = Some(BackupTeller(teller.clone()));
    assert_eq!(text_of(&events(&chain, &request)), "Hello");

    let heard = c.heard.lock().unwrap().clone();
    let [.., asked, partial, go_on] = heard.as_slice() else {
        panic!("{heard:?}")
    };
    assert!(asked.contains("<c/m3 for a/m1,b/m2>"), "{asked}");
    assert_eq!(partial, "Hel");
    assert!(go_on.starts_with("Continue seamlessly"), "{go_on}");
    assert!(!a.heard.lock().unwrap().concat().contains('<'));
    let answers = teller.0.lock().unwrap().clone();
    assert_eq!(answers, [("a/m1".to_string(), AnsweredBy::BackupText)]);
}

/// The turn asks again after a blank answer, so it is neither a mention nor the main model being back.
#[test]
fn a_blank_answer_counts_for_neither_model() {
    let down = || Err(ModelError::Unavailable("down".into()));
    let a = Scripted::new(vec![Scripted::ok(" \n"), down()]);
    let b = Scripted::new(vec![Scripted::ok("")]);
    let (chain, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
    let teller = Arc::new(Teller::default());
    let mut request = req("m1");
    request.on_backup = Some(BackupTeller(teller.clone()));
    events(&chain, &request);
    events(&chain, &request);
    assert_eq!((a.calls(), b.calls()), (2, 1));
    assert!(teller.0.lock().unwrap().is_empty());
}

/// The main model's cut can be tried again; what stopped its backup can't.
#[test]
fn an_answer_cut_off_with_no_backup_left_fails_with_the_error_worth_retrying() {
    let cut = ModelError::Unavailable("cut".into());
    let no_access = map_http_error(403, &[], "unauthorized: not licensed to use Copilot\n");
    let partly = |text: &str, error| Ok(vec![Ok(ModelEvent::TextDelta(text.into())), Err(error)]);
    for backup in [
        Err(no_access),
        partly("l", ModelError::QuotaExhausted("used up".into())),
    ] {
        let a = Scripted::new(vec![partly("Hel", cut.clone())]);
        let b = Scripted::new(vec![backup]);
        let (chain, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
        let stream = chain.complete(&req("m1"), &CancelToken::new()).unwrap();
        assert_eq!(stream.last(), Some(Err(cut.clone())));
        assert_eq!(b.calls(), 1);
    }

    // The backup had begun, so it is asked to go on before anyone waits for the main sign-in.
    let refused = Err(ModelError::SignInRefused {
        provider: None,
        why: "HTTP 401".into(),
    });
    let a = Scripted::new(vec![refused]);
    let b = Scripted::new(vec![partly("Hel", cut.clone())]);
    let (chain, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
    let stream = chain.complete(&req("m1"), &CancelToken::new()).unwrap();
    assert_eq!(stream.last(), Some(Err(cut)));
}

fn retrying(chain: FailoverChain) -> RetryingExecutor {
    let clock = Arc::new(ManualClock::new(0));
    RetryingExecutor::new(
        Arc::new(chain),
        RetryPolicy::default(),
        clock.clone(),
        Arc::new(SeqRng::default()),
        Arc::new(RecordingSleeper::advancing(clock)),
        Arc::new(MemorySink::default()),
    )
}

/// The backup fails once more before it goes on. The refused sign-in must not end the answer.
#[test]
fn a_cut_answer_is_asked_for_again_while_the_main_sign_in_is_refused() {
    let refused = || {
        Err(ModelError::SignInRefused {
            provider: None,
            why: "HTTP 401".into(),
        })
    };
    let down = || ModelError::Unavailable("503".into());
    let a = Scripted::new(vec![refused(), refused(), refused()]);
    let b = Scripted::new(vec![
        Ok(vec![Ok(ModelEvent::TextDelta("Hel".into())), Err(down())]),
        Err(down()),
        Scripted::ok("lo"),
    ]);
    let (failover, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
    assert_eq!(text_of(&events(&retrying(failover), &req("m1"))), "Hello");
    assert_eq!((a.calls(), b.calls()), (3, 3));

    // The same when it had only thought so far.
    let a = Scripted::new(vec![refused(), refused(), refused()]);
    let b = Scripted::new(vec![
        Ok(vec![
            Ok(ModelEvent::ThinkingDelta("Hm".into())),
            Err(down()),
        ]),
        Err(down()),
        Scripted::ok("Hello"),
    ]);
    let (failover, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
    assert_eq!(text_of(&events(&retrying(failover), &req("m1"))), "Hello");
    assert_eq!((a.calls(), b.calls()), (3, 3));

    // Before the answer begins, the turn can wait for the sign-in.
    let a = Scripted::new(vec![refused()]);
    let b = Scripted::new(vec![Err(down())]);
    let (failover, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
    let error = fail(&retrying(failover), &req("m1"));
    assert!(
        matches!(&error, ModelError::SignInRefused { provider: Some(p), .. } if p == "a"),
        "{error:?}"
    );
}

/// Status names the sign-in to mend by the error the chain ends with.
#[test]
fn with_no_model_to_try_again_a_lost_sign_in_of_the_lanes_own_model_is_what_is_reported() {
    let lost = || map_http_error(403, &[], "unauthorized: not licensed to use Copilot\n");
    let spent = || ModelError::QuotaExhausted("none left".into());
    let down = || ModelError::Unavailable("503".into());
    let cases = [
        (lost(), spent(), lost()),
        // The backup may be back in a moment.
        (lost(), down(), down()),
        // Not the lane's own sign-in, so it isn't blamed for it.
        (spent(), lost(), lost()),
        (spent(), spent(), spent()),
    ];
    for (first, second, reported) in cases {
        let a = Scripted::new(vec![Err(first)]);
        let b = Scripted::new(vec![Err(second)]);
        let (chain, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
        let error = fail(&chain, &req("m1"));
        assert_eq!(error.to_string(), reported.to_string());
    }
}

/// The backup said it all before its stream dropped, so there was nothing left to add.
#[test]
fn what_a_backup_wrote_before_it_was_cut_counts() {
    let down = || ModelError::Unavailable("503".into());
    let a = Scripted::new(vec![Err(down()), Err(down())]);
    let b = Scripted::new(vec![
        Ok(vec![Ok(ModelEvent::TextDelta("Hello".into())), Err(down())]),
        Scripted::ok(""),
    ]);
    let (failover, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
    let teller = Arc::new(Teller::default());
    let mut request = req("m1");
    request.on_backup = Some(BackupTeller(teller.clone()));
    assert_eq!(text_of(&events(&retrying(failover), &request)), "Hello");
    let answers = teller.0.lock().unwrap().clone();
    assert_eq!(answers, [("a/m1".to_string(), AnsweredBy::BackupText)]);
}

/// The backup added nothing to what the main model wrote, or only rested, so it told nobody anything.
#[test]
fn a_backup_that_adds_nothing_does_not_count() {
    let cut = || ModelError::Unavailable("cut".into());
    let rest = ContentBlock::tool_use("r1", "rest", json!({"reason": "NO_REPLY"}));
    for (main, backup) in [
        (
            Ok(vec![Ok(ModelEvent::TextDelta("Hello".into())), Err(cut())]),
            Scripted::ok(" "),
        ),
        (
            Err(cut()),
            Ok(vec![
                Ok(ModelEvent::Block(rest)),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ]),
        ),
    ] {
        let a = Scripted::new(vec![main]);
        let b = Scripted::new(vec![backup]);
        let (chain, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
        let teller = Arc::new(Teller::default());
        let mut request = req("m1");
        request.on_backup = Some(BackupTeller(teller.clone()));
        events(&chain, &request);
        assert_eq!(b.calls(), 1);
        assert!(teller.0.lock().unwrap().is_empty());
    }
}

/// A blocked model's older one takes over, whether that is the lane's own or a backup. The lane's
/// own model hasn't answered, so nothing says that it is back.
#[test]
fn an_older_models_answer_does_not_say_the_main_one_is_back() {
    for (blocked, asked) in [("m1", (1, 0)), ("m2", (0, 1))] {
        let a = Scripted::new(vec![Scripted::ok("older")]);
        let b = Scripted::new(vec![Scripted::ok("older")]);
        let (chain, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
        let teller = Arc::new(Teller::default());
        let mut request = req("m1");
        request.on_backup = Some(BackupTeller(teller.clone()));
        request.fallback = Some(ouro_core::ModelFallback {
            from: blocked.into(),
            to: "m0".into(),
            answered: false,
            backup_outage: None,
        });
        assert_eq!(text_of(&events(&chain, &request)), "older");
        assert_eq!((a.calls(), b.calls()), asked);
        assert!(teller.0.lock().unwrap().is_empty(), "{blocked}");
    }
}

#[test]
fn fabricated_fallback_metadata_keeps_the_outage_and_names_the_older_responder() {
    let main = Scripted::new(vec![]);
    let backup = Scripted::new(vec![Scripted::ok("synthetic answer")]);
    let (chain, _) = chain(vec![
        entry("primary", "main", &main),
        entry("secondary", "newer", &backup),
    ]);
    let teller = Arc::new(Teller::default());
    let mut request = req("main");
    request.on_backup = Some(BackupTeller(teller.clone()));
    request.fallback = Some(ouro_core::ModelFallback {
        from: "newer".into(),
        to: "older".into(),
        answered: false,
        backup_outage: Some(Arc::new(ouro_core::BackupOutage {
            backup: "secondary/newer".into(),
            out: vec![(
                "primary/main".into(),
                ModelError::Unreachable("fabricated outage".into()),
            )],
        })),
    });
    let original = request.clone();
    assert_eq!(text_of(&events(&chain, &request)), "synthetic answer");
    assert_eq!((main.calls(), backup.calls()), (0, 1));
    let heard = backup.heard.lock().unwrap().concat();
    assert!(
        heard.contains("<secondary/older for primary/main>"),
        "{heard}"
    );
    assert_eq!(heard.matches("<secondary/").count(), 1);
    assert_eq!(request, original);
    assert!(teller.0.lock().unwrap().is_empty());
}

#[test]
fn fabricated_error_metadata_retains_outages_at_open_stream_and_continuation() {
    let down = ModelError::Unreachable("fabricated outage".into());
    let metadata = ModelError::RefusedForNow {
        category: "synthetic".into(),
        fallback: ouro_core::ModelFallback {
            from: "newer".into(),
            to: "older".into(),
            answered: false,
            backup_outage: None,
        },
    };
    let part_then = |error| {
        Ok(vec![
            Ok(ModelEvent::TextDelta("synthetic".into())),
            Err(error),
        ])
    };
    for (first, second) in [
        (Err(down.clone()), Err(metadata.clone())),
        (Err(down.clone()), part_then(metadata.clone())),
        (part_then(down.clone()), Err(metadata.clone())),
    ] {
        let main = Scripted::new(vec![first]);
        let backup = Scripted::new(vec![second]);
        let (chain, _) = chain(vec![
            entry("primary", "main", &main),
            entry("secondary", "newer", &backup),
        ]);
        let error = fail(&chain, &req("main"));
        let ModelError::RefusedForNow { category, fallback } = error else {
            panic!("expected fabricated metadata");
        };
        assert_eq!(category, "synthetic");
        assert_eq!(
            (&*fallback.from, &*fallback.to, fallback.answered),
            ("newer", "older", false)
        );
        assert_eq!(
            fallback.backup_outage.unwrap().as_ref(),
            &ouro_core::BackupOutage {
                backup: "secondary/newer".into(),
                out: vec![("primary/main".into(), down.clone())],
            }
        );
        assert_eq!((main.calls(), backup.calls()), (1, 1));
    }
}

#[test]
fn fabricated_outage_metadata_is_request_local_and_does_not_change_fallback_rules() {
    let outage = Arc::new(ouro_core::BackupOutage {
        backup: "secondary/newer".into(),
        out: vec![(
            "primary/main".into(),
            ModelError::Unavailable("synthetic".into()),
        )],
    });
    for (provider, snapshot, answered, told) in [
        ("secondary", Some(outage.clone()), false, true),
        ("secondary", Some(outage.clone()), true, true),
        ("other", Some(outage.clone()), false, false),
        ("secondary", None, false, false),
    ] {
        let model = Scripted::new(vec![Scripted::ok("synthetic answer")]);
        let (chain, _) = chain(vec![entry(provider, "newer", &model)]);
        let mut request = req("newer");
        request.on_backup = Some(BackupTeller(Arc::new(Teller::default())));
        request.fallback = Some(ouro_core::ModelFallback {
            from: "newer".into(),
            to: "older".into(),
            answered,
            backup_outage: snapshot,
        });
        let fallback = request.fallback.as_ref().unwrap();
        assert_eq!(
            fallback.label(),
            "[Answered by Older, because a safety check stopped Newer.]"
        );
        assert!(request.may_ask("newer").is_ok());
        assert!(request.may_ask("different").is_err());
        let saved = serde_json::to_value(&request).unwrap();
        assert_eq!(
            saved["fallback"],
            json!({
                "from": "newer", "to": "older", "answered": answered,
            })
        );
        let restored: ModelRequest = serde_json::from_value(saved).unwrap();
        assert!(restored.fallback.unwrap().backup_outage.is_none());
        events(&chain, &request);
        let heard = model.heard.lock().unwrap().concat();
        assert_eq!(heard.contains("<secondary/older for primary/main>"), told);
        assert_eq!(heard.matches("<").count(), usize::from(told));
    }
}

/// With no other model to ask, the turn still hears whose sign-in to wait for.
#[test]
fn a_sign_in_refused_partway_names_its_provider() {
    let a = Scripted::new(vec![Ok(vec![
        Ok(ModelEvent::TextDelta("Hel".into())),
        Err(ModelError::SignInRefused {
            provider: None,
            why: "HTTP 401".into(),
        }),
    ])]);
    let (chain, _) = chain(vec![entry("a", "m1", &a)]);
    let stream = chain.complete(&req("m1"), &CancelToken::new()).unwrap();
    let last = stream.last();
    assert!(
        matches!(&last, Some(Err(ModelError::SignInRefused { provider: Some(p), .. })) if p == "a"),
        "{last:?}"
    );
}

#[test]
fn lane_guard_blocks_cross_lane_requests_and_entries() {
    let a = Scripted::new(vec![Scripted::ok("a")]);
    let (c, _) = chain(vec![entry("a", "m1", &a)]);
    let mut inner = req("x");
    inner.lane = "inner".into();
    assert!(matches!(fail(&c, &inner), ModelError::Invalid(m) if m.contains("lane")));
    assert_eq!(a.calls(), 0);

    let wrong = FailoverEntry::new("inner", "p", "m", a.clone());
    let built = FailoverChain::new(
        "outward",
        vec![entry("a", "m1", &a), wrong],
        Arc::new(MemorySink::default()),
        Arc::new(ManualClock::new(0)),
    );
    assert!(matches!(built, Err(ModelError::Invalid(m)) if m.contains("never fall back")));
    assert!(
        FailoverChain::new(
            "outward",
            vec![],
            Arc::new(MemorySink::default()),
            Arc::new(ManualClock::new(0))
        )
        .is_err()
    );
}

#[test]
fn exhausted_chain_returns_the_error_that_can_be_retried_soonest_and_logs() {
    let a = Scripted::new(vec![Err(ModelError::Unavailable("a down".into()))]);
    let b = Scripted::new(vec![Err(ModelError::RateLimited {
        retry_after_ms: Some(5),
    })]);
    let (c, sink) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
    assert_eq!(
        fail(&c, &req("x")),
        ModelError::Unavailable("a down".into())
    );
    assert_eq!(
        sink.names(),
        ["provider_failover", "provider_failover_exhausted"]
    );
    assert_eq!(c.transitions()[1].to_provider, None);
    assert!(c.transitions()[1].describe().contains("no fallback left"));
}

#[test]
fn a_cancelled_request_is_no_failure_of_its_provider() {
    struct CancelledMidway;
    impl ModelExecutor for CancelledMidway {
        fn complete(&self, _: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
            c.cancel();
            Err(ModelError::Unavailable("connection closed".into()))
        }
    }
    let b = Scripted::new(vec![Scripted::ok("unwanted")]);
    let (c, sink) = chain(vec![
        FailoverEntry::new("outward", "a", "m1", Arc::new(CancelledMidway)),
        entry("b", "m2", &b),
    ]);
    assert!(c.complete(&req("x"), &CancelToken::new()).is_err());
    assert_eq!(b.calls(), 0);
    assert!(c.transitions().is_empty());
    assert!(sink.events().is_empty());
}

#[test]
fn moving_to_the_next_provider_is_heard_as_a_beat() {
    let a = Scripted::new(vec![Err(ModelError::Unreachable("a down".into()))]);
    let b = Scripted::new(vec![Scripted::ok("from b")]);
    let (c, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
    let cancel = CancelToken::new();
    assert!(c.complete(&req("x"), &cancel).is_ok());
    assert_eq!(cancel.beats(), 1);
}

#[test]
fn a_lone_provider_never_fails_over_by_itself() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::json(503, &json!({})));
    let p = AnthropicProvider::new(AnthropicConfig::new("test-key"), t.clone());
    assert!(fail(&p, &req("claude-x")).is_outage());
    assert_eq!(t.request_count(), 1);
}

#[test]
fn chain_over_real_adapters_falls_from_anthropic_outage_to_compat() {
    let ta = Arc::new(FakeTransport::new());
    ta.push(FakeResponse::json(
        529,
        &json!({"error":{"message":"overloaded"}}),
    ));
    let tb = Arc::new(FakeTransport::new());
    tb.push(FakeResponse::sse(
        "data: {\"choices\":[{\"delta\":{\"content\":\"backup\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    ));
    let a: Arc<dyn ModelExecutor> =
        Arc::new(AnthropicProvider::new(AnthropicConfig::new("test-key"), ta));
    let b: Arc<dyn ModelExecutor> = Arc::new(OpenAiCompatibleProvider::new(
        OpenAiCompatConfig::generic("g", "https://g.test/v1", "test-key"),
        tb.clone(),
    ));
    let sink = Arc::new(MemorySink::default());
    let c = FailoverChain::new(
        "inner",
        vec![
            FailoverEntry::new("inner", "anthropic", "claude-x", a),
            FailoverEntry::new("inner", "compat", "other-model", b),
        ],
        sink.clone(),
        Arc::new(ManualClock::new(0)),
    )
    .unwrap();
    let mut r = req("whatever");
    r.lane = "inner".into();
    assert_eq!(text_of(&events(&c, &r)), "backup");
    assert_eq!(body(&tb, 0)["model"], "other-model");
    assert_eq!(sink.names(), ["provider_failover"]);
}

#[test]
fn mid_stream_outage_after_partial_text_fails_over_and_continues() {
    let a = Scripted::new(vec![Ok(vec![
        Ok(ModelEvent::TextDelta("Hello ".into())),
        Err(ModelError::Unavailable(
            "connection reset mid-stream".into(),
        )),
    ])]);
    let b = Scripted::new(vec![Scripted::ok("world!")]);
    let (c, sink) = chain(vec![entry("primary", "m1", &a), entry("backup", "m2", &b)]);
    let ev = events(&c, &req("ignored"));
    assert_eq!(text_of(&ev), "Hello world!");
    let t = c.transitions();
    assert_eq!(t.len(), 1);
    assert!(t[0].mid_stream);
    assert!(t[0].describe().contains("(mid-stream)"));
    assert_eq!(sink.events()[0].attrs["mid_stream"], json!(true));
}

#[test]
fn the_next_model_counts_as_alive_while_it_is_asked_midway_through_a_reply() {
    struct Notes(Mutex<Option<Alive>>);
    impl ModelExecutor for Notes {
        fn complete(&self, _: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
            *self.0.lock().unwrap() = Some(c.alive_inside());
            Ok(Box::new(Scripted::ok("world!")?.into_iter()))
        }
    }
    let a = Scripted::new(vec![Ok(vec![
        Ok(ModelEvent::TextDelta("Hello ".into())),
        Err(ModelError::Unavailable("connection reset".into())),
    ])]);
    let b = Arc::new(Notes(Mutex::default()));
    let (c, _) = chain(vec![
        entry("primary", "m1", &a),
        FailoverEntry::new("outward", "backup", "m2", b.clone()),
    ]);
    let cancel = CancelToken::new();
    let said: Vec<_> = c.complete(&req("ignored"), &cancel).unwrap().collect();
    assert!(said.iter().all(Result::is_ok), "{said:?}");
    assert_eq!(*b.0.lock().unwrap(), Some(Alive::ModelOpen));
    assert_eq!(cancel.alive_inside(), Alive::Nothing);
}

#[test]
fn mid_stream_outage_after_tool_use_does_not_fail_over() {
    let a = Scripted::new(vec![Ok(vec![
        Ok(ModelEvent::Block(ContentBlock::tool_use(
            "t1",
            "write_file",
            json!({}),
        ))),
        Err(ModelError::Unavailable("drop after tool use".into())),
    ])]);
    let b = Scripted::new(vec![Scripted::ok("should not run")]);
    let (c, _) = chain(vec![entry("primary", "m1", &a), entry("backup", "m2", &b)]);
    let stream = c.complete(&req("x"), &CancelToken::new()).unwrap();
    let collected: Vec<_> = stream.collect();
    assert!(collected.iter().any(|r| r.is_err()));
    assert_eq!(b.calls(), 0, "never duplicate after tool use emitted");
}

#[test]
fn mid_stream_non_outage_error_does_not_fail_over() {
    let a = Scripted::new(vec![Ok(vec![
        Ok(ModelEvent::TextDelta("start".into())),
        Err(ModelError::Invalid(
            "tool `read` arguments are not JSON".into(),
        )),
    ])]);
    let b = Scripted::new(vec![Scripted::ok("never")]);
    let (c, _) = chain(vec![entry("primary", "m1", &a), entry("backup", "m2", &b)]);
    let stream = c.complete(&req("x"), &CancelToken::new()).unwrap();
    let collected: Vec<_> = stream.collect();
    assert!(matches!(
        collected.last(),
        Some(Err(ModelError::Invalid(_)))
    ));
    assert_eq!(b.calls(), 0);
}
