//! An agent that holds two Copilot sign-ins: which one a request uses, and when it moves.

use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::NullSink;
use ouro_core::{
    CancelToken, Clock, ManualClock, Message, ModelError, ModelEvent, ModelExecutor, ModelRequest,
};
use ouro_daemon::credentials::{CredentialLookup, CredentialManager, SECOND_COPILOT};
use ouro_daemon::providers::{
    CheckedSignIns, build_lane_executor, check_sign_ins, mend_vault_copies, renew_sign_ins,
    test_second_sign_in,
};
use ouro_daemon::{KeychainBackend, MemoryKeychain, VaultSecretBackend};
use ouro_mind::{AgentConfig, Bundle, LaneName};
use ouro_providers::{
    BuildContext, FakeResponse, FakeTransport, HttpRequest, HttpResponse, HttpTransport,
    TransportError,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Barrier, Mutex};

const FIRST: &str = "gho_first_0123456789";
const SECOND: &str = "github_pat_second_0123456789";
/// What someone made on another machine to replace [`SECOND`].
const NEWER: &str = "github_pat_newer_0123456789";
const NOT_LICENSED: (u16, &str) = (403, "unauthorized: not licensed to use Copilot\n");
const REVOKED: (u16, &str) = (401, "Bad credentials");
/// What GitHub answers a fine-grained token at the swap (ourostack/ouroboros#3851).
const NOT_SWAPPED: (u16, &str) = (404, r#"{"message":"Not Found"}"#);
const OUT_OF_QUOTA: (u16, &str) = (402, "you have no quota left");

/// What GitHub answers one token at the swap, the model listing and the model call. `None` is what
/// one that works gets.
#[derive(Default, Clone, Copy)]
struct Takes {
    swap: Option<(u16, &'static str)>,
    listing: Option<(u16, &'static str)>,
    call: Option<(u16, &'static str)>,
}

impl Takes {
    fn all(refusal: (u16, &'static str)) -> Self {
        Self {
            swap: Some(REVOKED),
            listing: Some(refusal),
            call: Some(refusal),
        }
    }

    fn call(refusal: (u16, &'static str)) -> Self {
        Self {
            call: Some(refusal),
            ..Self::default()
        }
    }
}

/// GitHub as these tests need it. A token swapped for a session keeps its name in it.
#[derive(Default)]
struct GitHub {
    takes: Mutex<BTreeMap<&'static str, Takes>>,
    /// Which token asked for a model, in order.
    calls: Mutex<Vec<&'static str>>,
    /// The end date sent with an answer about the rate limits, or how that request fails.
    end: Mutex<Option<Result<&'static str, u16>>>,
    /// The same for [`NEWER`].
    newer_end: Mutex<Option<Result<&'static str, u16>>>,
    /// The only integration id whose model listing [`NEWER`] gets.
    newer_id: Option<&'static str>,
    /// A token whose next model listing GitHub refuses by mistake.
    wrongly_refused: Mutex<Option<&'static str>>,
    /// Holds every refused model call until as many have come.
    together: Option<Barrier>,
}

impl GitHub {
    fn set(&self, token: &'static str, takes: Takes) {
        self.takes.lock().unwrap().insert(token, takes);
    }

    fn calls(&self) -> Vec<&'static str> {
        std::mem::take(&mut self.calls.lock().unwrap())
    }
}

impl HttpTransport for GitHub {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        let sent = req.header("authorization").unwrap();
        let token = [FIRST, SECOND, NEWER]
            .into_iter()
            .find(|t| sent.contains(t))
            .unwrap();
        let takes = self
            .takes
            .lock()
            .unwrap()
            .get(token)
            .copied()
            .unwrap_or_default();
        let (refusal, fine) = if req.url.contains("/copilot_internal/") {
            let session = format!("session-{token}");
            let answer = json!({"token": session, "expires_at": 9_999_999_999u64});
            (takes.swap, FakeResponse::json(200, &answer))
        } else if req.url == "https://api.github.com/rate_limit" {
            assert_ne!(token, FIRST, "only a personal access token has an end date");
            let mut fine = FakeResponse::json(200, &json!({}));
            let end = if token == NEWER {
                *self.newer_end.lock().unwrap()
            } else {
                *self.end.lock().unwrap()
            };
            if let Some(Ok(date)) = end {
                let name = "GitHub-Authentication-Token-Expiration";
                fine.headers.push((name.into(), date.into()));
            }
            (end.and_then(Result::err).map(|status| (status, "no")), fine)
        } else if req.url.ends_with("/responses") {
            assert_eq!(token, SECOND, "only the test of the second searches");
            (None, FakeResponse::json(200, &json!({"output": []})))
        } else if req.url.ends_with("/models") {
            let model = json!({"id": "new-model", "supported_endpoints": ["/chat/completions"]});
            let id = req.header("copilot-integration-id");
            let mistaken = self
                .wrongly_refused
                .lock()
                .unwrap()
                .take_if(|wrong| *wrong == token)
                .is_some();
            let wrong_id = token == NEWER && self.newer_id.is_some() && self.newer_id != id;
            (
                takes
                    .listing
                    .or(wrong_id.then_some(REVOKED))
                    .or(mistaken.then_some(REVOKED)),
                FakeResponse::json(200, &json!({"data": [model]})),
            )
        } else {
            self.calls.lock().unwrap().push(token);
            if let Some(together) = self.together.as_ref().filter(|_| takes.call.is_some()) {
                together.wait();
            }
            let said =
                json!({"choices": [{"delta": {"content": "Here."}, "finish_reason": "stop"}]});
            let said = format!("data: {said}\n\ndata: [DONE]\n\n");
            (takes.call, FakeResponse::sse(&said))
        };
        let one = FakeTransport::new();
        one.push(refusal.map_or(fine, |(status, body)| FakeResponse::new(status, body)));
        one.send(req)
    }
}

struct Agent {
    creds: Arc<CredentialManager>,
    github: Arc<GitHub>,
    clock: Arc<ManualClock>,
    model: Arc<dyn ModelExecutor>,
}

fn holding(stored: &[(&str, &str)], github: GitHub) -> Agent {
    let creds = CredentialManager::new("two", Arc::new(SecretRedactor::new()))
        .with_keychain(Arc::new(MemoryKeychain::new()));
    for (name, secret) in stored {
        creds.store(name, secret).unwrap();
    }
    let (creds, github) = (Arc::new(creds), Arc::new(github));
    let clock = Arc::new(ManualClock::new(1_000_000));
    let model = lane(&creds, &github, &clock);
    Agent {
        creds,
        github,
        clock,
        model,
    }
}

fn config() -> AgentConfig {
    let lane = json!({"provider": "github-copilot", "model": "new-model"});
    let dir = tempfile::tempdir().unwrap();
    let agent = json!({"name": "two", "outward": lane, "inner": lane});
    std::fs::write(dir.path().join("agent.json"), agent.to_string()).unwrap();
    Bundle::load(dir.path()).unwrap().agent
}

fn lane(
    creds: &Arc<CredentialManager>,
    github: &Arc<GitHub>,
    clock: &Arc<ManualClock>,
) -> Arc<dyn ModelExecutor> {
    build_lane_executor(
        &config(),
        LaneName::Outward,
        creds,
        &CredentialLookup::default(),
        github.clone(),
        clock.clone(),
        Arc::new(NullSink),
    )
    .unwrap()
}

fn two() -> Agent {
    holding(
        &[("github-copilot", FIRST), (SECOND_COPILOT, SECOND)],
        GitHub::default(),
    )
}

impl Agent {
    fn ask(&self) -> Result<String, ModelError> {
        ask(self.model.as_ref())
    }

    fn sign_in(&self, name: &str) -> Value {
        let all = self.creds.sign_ins(self.clock.now_ms());
        let found = all.into_iter().find(|s| s["credential"] == name);
        found.unwrap_or_default()
    }
}

fn ask(model: &dyn ModelExecutor) -> Result<String, ModelError> {
    let request = ModelRequest::new("outward", "new-model", vec![Message::user_text("Hi?")]);
    let mut said = String::new();
    for event in model.complete(&request, &CancelToken::new())? {
        if let ModelEvent::TextDelta(text) = event? {
            said.push_str(&text);
        }
    }
    Ok(said)
}

/// GitHub refuses the swap, so the token itself is sent and refused where it is used: at the
/// listing, or only at the model call.
#[test]
fn a_refused_first_sign_in_is_answered_by_the_second_in_the_same_request() {
    let at_the_call = Takes {
        listing: None,
        ..Takes::all(REVOKED)
    };
    for refused in [at_the_call, Takes::all(REVOKED), Takes::all(NOT_LICENSED)] {
        let agent = two();
        agent.github.set(FIRST, refused);
        assert_eq!(agent.ask().unwrap(), "Here.");
        assert_eq!(agent.github.calls().last(), Some(&SECOND));
        let first = agent.sign_in("github-copilot");
        assert!(first["refused"].is_object(), "{first}");
        assert_eq!(agent.sign_in(SECOND_COPILOT)["refused"], Value::Null);
    }
}

#[test]
fn the_first_is_asked_again_once_a_minute_and_used_from_when_it_works() {
    let agent = two();
    agent.github.set(FIRST, Takes::call(NOT_LICENSED));
    assert_eq!(agent.ask().unwrap(), "Here.");
    assert_eq!(agent.github.calls(), [FIRST, SECOND]);
    agent.ask().unwrap();
    assert_eq!(agent.github.calls(), [SECOND]);

    agent.clock.advance(60_000);
    agent.ask().unwrap();
    assert_eq!(agent.github.calls(), [FIRST, SECOND]);

    agent.github.set(FIRST, Takes::default());
    agent.clock.advance(60_000);
    agent.ask().unwrap();
    agent.ask().unwrap();
    assert_eq!(agent.github.calls(), [FIRST, FIRST]);
    assert_eq!(agent.sign_in("github-copilot")["refused"], Value::Null);
}

#[test]
fn only_a_sign_in_that_is_turned_away_moves_to_the_second() {
    let denied = r#"{"error":{"message":"this content is not allowed by policy"}}"#;
    for (status, body) in [
        OUT_OF_QUOTA,
        (400, "bad request"),
        (403, denied),
        (403, "Forbidden"),
        (403, "you said: unauthorized: not licensed to use Copilot"),
    ] {
        let agent = two();
        agent.github.set(FIRST, Takes::call((status, body)));
        let error = agent.ask().unwrap_err();
        assert!(
            !matches!(error, ModelError::SignInRefused { .. }),
            "{error}"
        );
        assert_eq!(agent.github.calls(), [FIRST], "{status} {body}");
    }
}

/// The turn then waits for a sign-in, as it does with one.
#[test]
fn a_second_that_cannot_help_leaves_the_turn_waiting_for_the_first() {
    for first in [REVOKED, NOT_LICENSED] {
        for second in [
            REVOKED,
            NOT_LICENSED,
            OUT_OF_QUOTA,
            (403, "Forbidden"),
            (404, "model_not_found"),
            (503, "down"),
            (429, "busy"),
        ] {
            let agent = two();
            agent.github.set(FIRST, Takes::all(first));
            agent.github.set(SECOND, Takes::call(second));
            for _ in 0..2 {
                let error = agent.ask().unwrap_err();
                assert!(
                    matches!(&error, ModelError::SignInRefused { why, .. }
                    if why.contains(first.1.trim())),
                    "{first:?} {second:?}: {error}"
                );
            }
            agent.github.set(FIRST, Takes::default());
            agent.clock.advance(60_000);
            assert_eq!(agent.ask().unwrap(), "Here.");
        }
    }
}

#[test]
fn an_error_the_request_caused_on_the_second_is_the_answer() {
    let agent = two();
    agent.github.set(FIRST, Takes::all(REVOKED));
    agent.github.set(SECOND, Takes::call((400, "bad request")));
    let error = agent.ask().unwrap_err();
    assert!(matches!(error, ModelError::InvalidRequest(_)), "{error}");
}

#[test]
fn one_sign_in_behaves_as_before() {
    let one = || holding(&[("github-copilot", FIRST)], GitHub::default());
    let agent = one();
    agent.github.set(FIRST, Takes::all(REVOKED));
    assert!(matches!(agent.ask(), Err(ModelError::SignInRefused { .. })));
    let agent = one();
    agent.github.set(FIRST, Takes::call(NOT_LICENSED));
    for _ in 0..2 {
        let error = agent.ask().unwrap_err();
        assert!(
            matches!(&error, ModelError::Invalid(why) if why.contains("HTTP 403")),
            "{error}"
        );
    }
    assert_eq!(agent.github.calls(), [FIRST, FIRST]);
    assert_eq!(check(&agent), None);

    // Only a second one is still a sign-in.
    let agent = holding(&[(SECOND_COPILOT, SECOND)], GitHub::default());
    assert_eq!(agent.ask().unwrap(), "Here.");
}

/// Both are refused before either moves on.
#[test]
fn two_requests_can_find_the_refusal_at_once() {
    let github = GitHub {
        together: Some(Barrier::new(2)),
        ..GitHub::default()
    };
    let agent = holding(
        &[("github-copilot", FIRST), (SECOND_COPILOT, SECOND)],
        github,
    );
    agent.github.set(FIRST, Takes::call(NOT_LICENSED));
    std::thread::scope(|s| {
        let turns = [s.spawn(|| agent.ask()), s.spawn(|| agent.ask())];
        for turn in turns {
            assert_eq!(turn.join().unwrap().unwrap(), "Here.");
        }
    });
    let mut calls = agent.github.calls();
    calls.sort_unstable();
    assert_eq!(calls, [FIRST, FIRST, SECOND, SECOND]);
}

/// A turn that began before `ouro-v2 auth` stored a new sign-in still asks with the old one.
#[test]
fn a_late_refusal_of_a_replaced_sign_in_says_nothing_about_the_new_one() {
    let agent = two();
    agent.github.set(FIRST, Takes::all(REVOKED));
    agent.creds.forget("github-copilot");
    let new = lane(&agent.creds, &agent.github, &agent.clock);
    agent.ask().unwrap();
    assert_eq!(agent.sign_in("github-copilot"), Value::Null);
    agent.github.set(FIRST, Takes::default());
    agent.github.calls();
    ask(new.as_ref()).unwrap();
    assert_eq!(agent.github.calls(), [FIRST]);
}

fn check(agent: &Agent) -> Option<Vec<Value>> {
    checked(agent).both
}

fn context(agent: &Agent) -> BuildContext {
    BuildContext {
        transport: agent.github.clone(),
        clock: agent.clock.clone(),
        sink: Arc::new(NullSink),
    }
}

fn checked(agent: &Agent) -> CheckedSignIns {
    check_sign_ins(&agent.creds, &context(agent))
}

#[test]
fn the_spare_is_checked_without_asking_a_model() {
    let agent = two();
    let checked = check(&agent).unwrap();
    assert_eq!(checked[0]["kind"], "OAuth app token");
    assert_eq!(checked[1]["kind"], "fine-grained personal access token");
    assert!(agent.github.calls().is_empty());
    let spare = agent.sign_in(SECOND_COPILOT);
    assert_eq!(
        (&spare["listed_ms_ago"], &spare["answered_ms_ago"]),
        (&json!(0), &Value::Null)
    );

    agent.github.set(SECOND, Takes::all(REVOKED));
    check(&agent).unwrap();
    let spare = agent.sign_in(SECOND_COPILOT);
    assert_eq!(spare["refused"]["of_listings"], true, "{spare}");
    agent.github.set(SECOND, Takes::default());
    check(&agent).unwrap();
    assert_eq!(agent.sign_in(SECOND_COPILOT)["refused"], Value::Null);

    // GitHub down says nothing either way.
    agent.github.set(SECOND, Takes::all((503, "down")));
    let checked = check(&agent).unwrap();
    assert!(
        checked[1]["unchecked"]
            .as_str()
            .unwrap()
            .contains("HTTP 503"),
        "{checked:?}"
    );

    // A listing doesn't show that a sign-in without a licence has one now.
    agent.github.set(FIRST, Takes::call(NOT_LICENSED));
    agent.github.set(SECOND, Takes::default());
    agent.ask().unwrap();
    check(&agent).unwrap();
    assert_eq!(
        agent.sign_in("github-copilot")["refused"]["of_listings"],
        false
    );
}

/// A keychain that can't be read for one of the two.
struct Locked(MemoryKeychain, &'static str);

impl KeychainBackend for Locked {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        if account == format!("providers/{}", self.1) {
            return Err("the keychain is locked".into());
        }
        self.0.get(service, account)
    }
    fn set(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        self.0.set(service, account, secret)
    }
    fn delete(&self, service: &str, account: &str) -> Result<(), String> {
        self.0.delete(service, account)
    }
    fn backend_name(&self) -> &'static str {
        "locked"
    }
}

#[test]
fn there_may_be_two_only_when_the_store_cannot_be_read() {
    let alone = holding(&[("github-copilot", FIRST)], GitHub::default());
    for agent in [two(), alone] {
        assert!(!checked(&agent).maybe_two);
    }
    let none = CredentialManager::new("two", Arc::new(SecretRedactor::new()))
        .with_keychain(Arc::new(MemoryKeychain::new()));
    assert!(!check_sign_ins(&Arc::new(none), &context(&two())).maybe_two);
    for locked in ["github-copilot", SECOND_COPILOT] {
        let agent = two();
        let creds = CredentialManager::new("two", Arc::new(SecretRedactor::new()))
            .with_keychain(Arc::new(Locked(MemoryKeychain::new(), locked)));
        if locked == SECOND_COPILOT {
            creds.store("github-copilot", FIRST).unwrap();
        }
        let checked = check_sign_ins(&Arc::new(creds), &context(&agent));
        assert!(checked.maybe_two && checked.both.is_none(), "{locked}");
    }
}

#[test]
fn a_fine_grained_spare_answers_as_it_is_and_says_when_it_ends() {
    let agent = two();
    let swap = |refusal| Takes {
        swap: Some(refusal),
        ..Takes::default()
    };
    agent.github.set(SECOND, swap(NOT_SWAPPED));
    *agent.github.end.lock().unwrap() = Some(Ok("1970-02-01 00:00:00 UTC"));
    let test = || {
        let redactor = SecretRedactor::new();
        test_second_sign_in(&config(), &agent.creds, &context(&agent), &redactor)["asked"].clone()
    };
    let asked = test();
    for one in asked.as_array().unwrap() {
        assert!(one["answered_ms"].is_number(), "{asked}");
    }
    let told = checked(&agent);
    assert_eq!(told.ends[0]["ends_ms"], 31 * 86_400_000u64);
    assert_eq!(agent.sign_in(SECOND_COPILOT)["refused"], Value::Null);

    agent.github.set(FIRST, Takes::all(REVOKED));
    assert_eq!(agent.ask().unwrap(), "Here.");

    // A swap that fails says that it was the swap.
    agent.github.set(SECOND, swap((503, "down")));
    let asked = test();
    for one in asked.as_array().unwrap() {
        let error = one["error"].as_str().unwrap();
        let says = "Copilot token exchange failed: HTTP 503";
        assert!(error.contains(says), "{asked}");
    }
}

#[test]
fn a_listing_does_not_end_what_a_model_refused_the_spare() {
    let agent = two();
    agent.github.set(FIRST, Takes::all(REVOKED));
    agent.github.set(SECOND, Takes::call(REVOKED));
    agent.ask().unwrap_err();
    check(&agent).unwrap();
    let refused = |agent: &Agent| agent.sign_in(SECOND_COPILOT)["refused"].clone();
    assert_eq!(refused(&agent)["of_listings"], false);
    // Asking a model with it on purpose does, though the first works again.
    agent.github.set(FIRST, Takes::default());
    agent.github.calls();
    let test = || {
        let ctx = context(&agent);
        let redactor = SecretRedactor::new();
        test_second_sign_in(&config(), &agent.creds, &ctx, &redactor)["asked"].clone()
    };
    let asked = test();
    assert!(
        asked[0]["error"].as_str().unwrap().contains("401"),
        "{asked}"
    );
    // Search answered after that, and the sign-in still counts as refused.
    assert_eq!(asked[1]["what"], "web search");
    assert!(asked[1]["answered_ms"].is_number(), "{asked}");
    assert!(!refused(&agent).is_null());
    agent.github.set(SECOND, Takes::default());
    let asked = test();
    let answered = |one: &Value| one["answered_ms"].is_number();
    assert!(asked.as_array().unwrap().iter().all(answered), "{asked}");
    assert!(agent.github.calls().iter().all(|token| *token == SECOND));
    assert_eq!(refused(&agent), Value::Null);

    // So does storing it again, even the same token.
    agent.github.set(FIRST, Takes::all(REVOKED));
    agent.github.set(SECOND, Takes::call(REVOKED));
    agent.ask().unwrap_err();
    assert!(!refused(&agent).is_null());
    agent.creds.store(SECOND_COPILOT, SECOND).unwrap();
    agent.creds.forget(SECOND_COPILOT);
    check(&agent).unwrap();
    assert_eq!(refused(&agent), Value::Null);
}

#[test]
fn a_spare_saved_as_the_first_is_told_as_one_sign_in() {
    let agent = two();
    assert_eq!(check(&agent).unwrap()[1]["same_token"], false);
    agent.creds.store("github-copilot", SECOND).unwrap();
    let checked = check(&agent).unwrap();
    assert_eq!(checked[1]["same_token"], true);
    assert!(!json!(checked).to_string().contains(SECOND));
}

#[test]
fn a_sign_in_with_no_date_to_read_is_named_as_that() {
    let undated = checked(&two()).undated;
    assert_eq!(undated.len(), 1);
    assert_eq!(undated[0]["credential"], "github-copilot");
    assert_eq!(undated[0]["none"], true);
}

#[test]
fn a_personal_access_token_says_when_it_ends() {
    // The clock stands at 1970-01-01 00:16:40.
    let ends = |agent: &Agent, said| {
        *agent.github.end.lock().unwrap() = said;
        checked(agent).ends
    };
    // As the only sign-in too.
    for agent in [
        two(),
        holding(&[("github-copilot", SECOND)], GitHub::default()),
    ] {
        for date in ["1970-02-01 00:00:00 UTC", "1970-01-31 16:00:00 -0800"] {
            let told = ends(&agent, Some(Ok(date)));
            assert_eq!(told.len(), 1);
            assert_eq!(told[0]["ends_ms"], 31 * 86_400_000u64, "{told:?}");
        }
    }
    let agent = two();
    for (said, why) in [
        (None, "gave no end date"),
        (Some(Ok("soon")), "couldn't be read"),
        (Some(Ok("1970-01-01 00:17:40 UTC")), "it can be wrong"),
        (Some(Err(503)), "503"),
    ] {
        let told = ends(&agent, said);
        assert_eq!(told[0]["credential"], SECOND_COPILOT);
        assert_eq!(told[0]["ends_ms"], Value::Null);
        assert!(
            told[0]["unknown"].as_str().unwrap().contains(why),
            "{told:?}"
        );
    }
    // A token kept for another address is never sent to GitHub's.
    let direct = json!({"token": SECOND, "base_url": "https://copilot.example"}).to_string();
    let told = checked(&holding(&[("github-copilot", &direct)], GitHub::default())).ends;
    assert!(
        told[0]["unknown"]
            .as_str()
            .unwrap()
            .contains("base_url of its own"),
        "{told:?}"
    );
    // One that GitHub refuses has a line for that.
    assert!(ends(&agent, Some(Err(401))).is_empty());
}

/// A vault that holds this as the first sign-in, and can't be written.
struct Holds(&'static str);

impl VaultSecretBackend for Holds {
    fn get_secret(&self, item: &str, field: &str) -> Result<Option<String>, String> {
        let first = (item, field) == ("providers/github-copilot", "apiKey");
        Ok(first.then(|| self.0.into()))
    }
    fn set_secret(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        panic!("a renewal never writes the vault")
    }
    fn delete_secret(&self, _: &str, _: &str) -> Result<(), String> {
        panic!("a renewal never writes the vault")
    }
    fn backend_name(&self) -> &'static str {
        "vaultwarden"
    }
}

/// An agent whose sign-in here is [`SECOND`], which ends in 20 hours, with `vault` in its vault.
fn ending_with(vault: &'static str, newer_end: Option<Result<&'static str, u16>>) -> Agent {
    let mut agent = holding(&[("github-copilot", SECOND)], GitHub::default());
    let creds = CredentialManager::new("two", Arc::new(SecretRedactor::new()))
        .with_keychain(Arc::new(MemoryKeychain::new()));
    creds.store("github-copilot", SECOND).unwrap();
    agent.creds = Arc::new(creds.with_vault(Arc::new(Holds(vault))));
    *agent.github.end.lock().unwrap() = Some(Ok("1970-01-01 20:16:40 UTC"));
    *agent.github.newer_end.lock().unwrap() = newer_end;
    agent
}

fn used(agent: &Agent) -> &'static str {
    lane(&agent.creds, &agent.github, &agent.clock)
        .complete(
            &ModelRequest::new("outward", "new-model", vec![Message::user_text("Hi?")]),
            &CancelToken::new(),
        )
        .unwrap()
        .for_each(drop);
    agent.github.calls()[0]
}

#[test]
fn one_that_can_be_renewed_is() {
    let renew = |agent: &Agent, take| renew_sign_ins(&agent.creds, &context(agent), take);
    for newer_end in [Some(Ok("1970-02-01 00:00:00 UTC")), None] {
        let agent = ending_with(NEWER, newer_end);
        assert_eq!(used(&agent), SECOND);
        // A dry run only says it.
        let planned = renew(&agent, false);
        assert!(
            planned[0]["did"].as_str().unwrap().contains("would take"),
            "{planned:?}"
        );
        assert_eq!(used(&agent), SECOND);
        let took = renew(&agent, true);
        assert_eq!(took[0]["ok"], true, "{took:?}");
        assert!(!json!(took).to_string().contains("github_pat_"));
        assert_eq!(used(&agent), NEWER);
        assert!(renew(&agent, true).is_empty());
    }
}

/// The vault's record has no place for the integration id, so the one kept here goes on with it.
#[cfg(not(windows))]
#[test]
fn a_newer_one_is_tried_with_the_integration_id_it_will_be_used_with() {
    for (id, takes) in [("mine", true), ("another", false)] {
        let github = GitHub {
            newer_id: Some(id),
            ..GitHub::default()
        };
        let mut agent = holding(&[("github-copilot", SECOND)], github);
        let creds = CredentialManager::new("two", Arc::new(SecretRedactor::new()))
            .with_keychain(Arc::new(MemoryKeychain::new()))
            .with_provider_vault(Arc::new(|_: &str| {
                Ok(Some(json!({"token": NEWER}).to_string().into()))
            }));
        let kept = json!({"token": SECOND, "integration_id": "mine"}).to_string();
        creds.store("github-copilot", &kept).unwrap();
        agent.creds = Arc::new(creds);
        *agent.github.end.lock().unwrap() = Some(Ok("1970-01-01 20:16:40 UTC"));
        let took = renew_sign_ins(&agent.creds, &context(&agent), true);
        assert_eq!(took.len(), usize::from(takes), "{took:?}");
        assert_eq!(used(&agent), if takes { NEWER } else { SECOND });
    }
}

#[test]
fn one_that_the_vault_cannot_better_stays() {
    let renew = |agent: &Agent| renew_sign_ins(&agent.creds, &context(agent), true);
    // The same token, or one that ends sooner.
    let sooner = Some(Ok("1970-01-01 10:00:00 UTC"));
    let same = ending_with(SECOND, None);
    let sooner = ending_with(NEWER, sooner);
    // GitHub turns the newer one away.
    let refused = ending_with(NEWER, None);
    refused.github.set(NEWER, Takes::all(REVOKED));
    for agent in [same, sooner, refused] {
        assert!(renew(&agent).is_empty());
        assert_eq!(used(&agent), SECOND);
    }
    // GitHub is down for it, so it isn't taken unproven, and that is said.
    let down = ending_with(NEWER, None);
    let answers = Takes {
        listing: Some((503, "down")),
        ..Takes::default()
    };
    down.github.set(NEWER, answers);
    assert_eq!(renew(&down)[0]["ok"], false);
    assert_eq!(used(&down), SECOND);
    // One that lasts longer than a week is left alone.
    let far = ending_with(NEWER, None);
    *far.github.end.lock().unwrap() = Some(Ok("1970-01-31 00:00:00 UTC"));
    assert!(renew(&far).is_empty());
}

/// Opens for the first sign-in only, as a vault that locks in between.
struct HalfOpen;

impl VaultSecretBackend for HalfOpen {
    fn get_secret(&self, item: &str, field: &str) -> Result<Option<String>, String> {
        match (item, field) {
            ("providers/github-copilot", "apiKey") => Ok(Some(FIRST.into())),
            ("providers/github-copilot", _) => Ok(None),
            _ => Err("the vault is locked".into()),
        }
    }
    fn set_secret(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        Err("read only".into())
    }
    fn delete_secret(&self, _: &str, _: &str) -> Result<(), String> {
        Err("read only".into())
    }
    fn backend_name(&self) -> &'static str {
        "vaultwarden"
    }
}

#[test]
fn a_second_that_cannot_be_read_does_not_stop_the_first() {
    let mut agent = two();
    let creds = CredentialManager::new("two", Arc::new(SecretRedactor::new()))
        .with_keychain(Arc::new(MemoryKeychain::new()))
        .with_vault(Arc::new(HalfOpen));
    agent.creds = Arc::new(creds);
    agent.model = lane(&agent.creds, &agent.github, &agent.clock);
    assert_eq!(agent.ask().unwrap(), "Here.");
    agent.github.set(FIRST, Takes::all(REVOKED));
    assert!(matches!(agent.ask(), Err(ModelError::SignInRefused { .. })));
    assert_eq!(check(&agent), None);
}

#[test]
fn the_same_token_is_not_a_second_sign_in() {
    let agent = two();
    let same = json!({"githubToken": FIRST}).to_string();
    let said = agent
        .creds
        .store(SECOND_COPILOT, &same)
        .unwrap_err()
        .to_string();
    assert!(
        said.contains("the same token") && !said.contains(FIRST),
        "{said}"
    );
    agent.creds.delete(SECOND_COPILOT).unwrap();
    assert!(!agent.creds.status(SECOND_COPILOT, false).configured);
    assert!(agent.creds.status("github-copilot", false).configured);
}

/// An agent whose own vault is on a server here.
struct WithVault {
    agent: Agent,
    server: ouro_vault::stand_in::StandIn,
    vault: ouro_vault::AgentVault,
    _home: tempfile::TempDir,
}

impl WithVault {
    /// Keeps `here` on this machine, and `there` in the vault.
    fn new(here: &[(&str, &str)], there: &[(&str, &str)]) -> Self {
        let home = tempfile::tempdir().unwrap();
        let server = ouro_vault::stand_in::StandIn::start("two@example.com", "open sesame");
        let vault = server.vault(home.path(), "two");
        for (name, text) in there {
            let item = format!("providers/{name}");
            vault.save_copilot_credential(&item, text).unwrap();
        }
        let creds = CredentialManager::new("two", Arc::new(SecretRedactor::new()))
            .with_keychain(Arc::new(MemoryKeychain::new()))
            .with_agent_vault(vault.clone());
        for (name, text) in here {
            creds.store(name, text).unwrap();
        }
        let mut agent = holding(here, GitHub::default());
        agent.creds = Arc::new(creds);
        Self {
            agent,
            server,
            vault,
            _home: home,
        }
    }

    /// [`FIRST`] here, and a copy in the vault that GitHub answers with `takes`.
    fn with_copy(takes: Takes) -> Self {
        let with = Self::new(&[("github-copilot", FIRST)], &[("github-copilot", SECOND)]);
        with.agent.github.set(SECOND, takes);
        with
    }

    fn mend(&self, save: bool) -> Vec<Value> {
        let said = mend_vault_copies(&self.agent.creds, &context(&self.agent), save);
        for token in [FIRST, SECOND, NEWER] {
            assert!(!json!(said).to_string().contains(token), "{said:?}");
        }
        said
    }

    fn kept(&self, name: &str) -> String {
        let item = format!("providers/{name}");
        let kept = self.vault.copilot_credential(&item).unwrap().unwrap();
        kept.to_string()
    }
}

#[test]
fn a_working_sign_in_is_saved_over_the_vault_copy_that_github_refuses() {
    let with_id = json!({"token": FIRST, "integration_id": "mine"}).to_string();
    for here in [FIRST, &with_id] {
        let with = WithVault::new(&[("github-copilot", here)], &[("github-copilot", SECOND)]);
        with.agent.github.set(SECOND, Takes::all(REVOKED));
        let planned = with.mend(false);
        assert!(
            planned[0]["did"].as_str().unwrap().contains("would save"),
            "{planned:?}"
        );
        assert!(with.kept("github-copilot").contains(SECOND));
        assert_eq!(with.mend(true)[0]["ok"], true);
        // The record `ouro` shares has no place for the integration id.
        assert_eq!(
            with.kept("github-copilot"),
            json!({"githubToken": FIRST}).to_string()
        );
        assert!(with.mend(true).is_empty());
    }
}

#[test]
fn each_sign_in_mends_only_its_own_copy() {
    let with = WithVault::new(
        &[("github-copilot", FIRST), (SECOND_COPILOT, SECOND)],
        &[("github-copilot", FIRST), (SECOND_COPILOT, NEWER)],
    );
    with.agent.github.set(NEWER, Takes::all(REVOKED));
    let first = with.kept("github-copilot");
    let mended = with.mend(true);
    assert_eq!(mended.len(), 1, "{mended:?}");
    assert_eq!(mended[0]["credential"], SECOND_COPILOT);
    assert!(with.kept(SECOND_COPILOT).contains(SECOND));
    assert_eq!(with.kept("github-copilot"), first);
}

#[test]
fn a_vault_copy_stays_unless_it_is_refused_and_the_one_here_works() {
    let down = Takes {
        listing: Some((503, "down")),
        ..Takes::default()
    };
    let dead = Takes::all(REVOKED);
    for (there, here) in [
        // It works, so it may be the newer one.
        (Takes::default(), Takes::default()),
        // Nothing clear was said about it.
        (down, Takes::default()),
        // The one here is refused, or unproven.
        (dead, dead),
        (dead, down),
    ] {
        let with = WithVault::with_copy(there);
        with.agent.github.set(FIRST, here);
        assert!(with.mend(true).is_empty());
        assert!(with.kept("github-copilot").contains(SECOND));
    }
    // GitHub refuses it once and takes it when asked again.
    let with = WithVault::with_copy(Takes::default());
    *with.agent.github.wrongly_refused.lock().unwrap() = Some(SECOND);
    assert!(with.mend(true).is_empty());
    assert_eq!(*with.agent.github.wrongly_refused.lock().unwrap(), None);
    assert!(with.kept("github-copilot").contains(SECOND));
    // GitHub takes it, but not with the integration id kept here.
    let with_id = json!({"token": FIRST, "integration_id": "mine"}).to_string();
    let mut with = WithVault::new(
        &[("github-copilot", &with_id)],
        &[("github-copilot", NEWER)],
    );
    with.agent.github = Arc::new(GitHub {
        newer_id: Some(ouro_providers::DEFAULT_COPILOT_INTEGRATION_ID),
        ..GitHub::default()
    });
    assert!(with.mend(true).is_empty());
    assert!(with.kept("github-copilot").contains(NEWER));
    // The vault has none.
    let with = WithVault::new(&[("github-copilot", FIRST)], &[]);
    assert!(with.mend(true).is_empty());
    let none = with.vault.copilot_credential("providers/github-copilot");
    assert!(none.unwrap().is_none());
}

/// Someone signs in on another machine while this one is still looking at the old copy.
#[test]
fn a_newer_vault_copy_saved_at_the_same_moment_survives() {
    let newer = json!({
        "schemaVersion": 1, "kind": "provider-credential", "provider": "github-copilot",
        "credentials": {"githubToken": NEWER}, "config": {}
    })
    .to_string();
    // After GitHub was asked about the old one: the look at the vault is shared for 30 s.
    let with = WithVault::with_copy(Takes::all(REVOKED));
    assert_eq!(with.mend(false).len(), 1);
    with.server.account().resave(0, &newer);
    assert!(with.mend(true).is_empty());
    assert!(with.kept("github-copilot").contains(NEWER));

    // After the vault was read again for the save.
    let with = WithVault::with_copy(Takes::all(REVOKED));
    with.server.account().before_save = Some(Box::new(move |account| account.resave(0, &newer)));
    let said = with.mend(true);
    assert_eq!(said[0]["ok"], false, "{said:?}");
    assert!(with.server.account().before_save.is_none());
    assert!(with.kept("github-copilot").contains(NEWER));
}
