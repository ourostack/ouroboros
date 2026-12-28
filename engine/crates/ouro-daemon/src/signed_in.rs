//! A provider asked with the agent's stored sign-in and, while the provider refuses that one, with
//! the second the agent may hold ([`SECOND_COPILOT`]).
//!
//! The second is looked up only once the first is refused, so an agent with one sign-in never pays
//! for looking. Nothing is locked while a provider answers: turns that find the same refusal at
//! once each move to the second by themselves.

use crate::credentials::{
    CredentialError, CredentialLookup, CredentialManager, SECOND_COPILOT, Standing, is_copilot,
};
use crate::heart::refused_sign_in::ASK_AGAIN;
use crate::providers::provider_settings;
use crate::{DaemonError, Result};
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::{CancelToken, Clock, ModelError, ModelExecutor, ModelRequest, ModelStream};
use ouro_providers::{
    BuildContext, CopilotAuth, HttpTransport, ProviderSettings, is_sign_in_turned_away, token_end,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, PoisonError};

/// Makes the `P` of a sign-in.
type Make<P> = Box<dyn Fn(ProviderSettings) -> P + Send + Sync>;

/// What `P` makes of one stored credential.
struct Held<P> {
    name: String,
    with: P,
    standing: Arc<Standing>,
}

/// `P` for each of the agent's sign-ins with one provider.
pub(crate) struct SignedIn<P> {
    first: Held<P>,
    creds: Arc<CredentialManager>,
    make: Make<P>,
    /// The second once it was looked up, or that there is none. A new one makes a new `SignedIn`
    /// ([`crate::Daemon::reload_credential`]).
    second: Mutex<Option<Option<Arc<Held<P>>>>>,
    lists: bool,
    clock: Arc<dyn Clock>,
    sink: Arc<dyn TelemetrySink>,
}

fn hold<P>(
    creds: &CredentialManager,
    name: &str,
    lookup: &CredentialLookup,
    make: &Make<P>,
) -> Result<Held<P>> {
    // Taken first: a credential replaced from here on has a standing of its own.
    let standing = creds.standing(name);
    let provider = || name.to_string();
    let found = creds.resolve(name, lookup).map_err(|error| match error {
        CredentialError::Backend { backend, detail } => DaemonError::CredentialUnreadable {
            provider: provider(),
            backend,
            why: detail,
        },
        _ => {
            standing.missing();
            DaemonError::CredentialRequired {
                provider: provider(),
            }
        }
    })?;
    let of = if name == SECOND_COPILOT {
        "github-copilot"
    } else {
        name
    };
    let settings = provider_settings(of, found.secret.as_str())?;
    if let ProviderSettings::Copilot(ref cfg) = settings {
        creds.register_redaction(cfg.credential_token());
    }
    Ok(Held {
        name: name.into(),
        with: make(settings),
        standing,
    })
}

impl<P> SignedIn<P> {
    /// An agent that holds only the second sign-in uses that one.
    pub(crate) fn new(
        provider: &str,
        creds: &Arc<CredentialManager>,
        lookup: &CredentialLookup,
        ctx: &BuildContext,
        make: impl Fn(ProviderSettings) -> P + Send + Sync + 'static,
    ) -> Result<Self> {
        let make: Make<P> = Box::new(make);
        let (first, second) = match hold(creds, provider, lookup, &make) {
            Err(missing @ DaemonError::CredentialRequired { .. }) if is_copilot(provider) => {
                let only = hold(creds, SECOND_COPILOT, &CredentialLookup::default(), &make);
                (only.map_err(|_| missing)?, Some(None))
            }
            first => (first?, (!is_copilot(provider)).then_some(None)),
        };
        Ok(Self {
            first,
            creds: Arc::clone(creds),
            make,
            second: Mutex::new(second),
            lists: false,
            clock: Arc::clone(&ctx.clock),
            sink: Arc::clone(&ctx.sink),
        })
    }

    fn look_up_second(&self) -> Result<Option<Arc<Held<P>>>> {
        let mut second = self.second.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(looked_up) = &*second {
            return Ok(looked_up.clone());
        }
        let lookup = CredentialLookup::default();
        let found = match hold(&self.creds, SECOND_COPILOT, &lookup, &self.make) {
            Ok(held) => Some(Arc::new(held)),
            Err(DaemonError::CredentialRequired { .. }) => None,
            // It may be readable the next time.
            Err(error) => return Err(error),
        };
        Ok(second.insert(found).clone())
    }

    fn second(&self) -> Option<Arc<Held<P>>> {
        self.look_up_second().unwrap_or_else(|error| {
            self.tell("second_sign_in_unread", SECOND_COPILOT, &error.to_string());
            None
        })
    }

    fn tell(&self, event: &'static str, credential: &str, why: &str) {
        self.sink.emit(
            TelemetryEvent::new("daemon", event, Level::Warn, self.clock.now_ms())
                .attr("credential", credential)
                .attr("why", why),
        );
    }

    fn first_refused_lately(&self) -> bool {
        let refused = self.first.standing.refused_ms_ago(self.clock.now_ms());
        refused.is_some_and(|ago| u128::from(ago) < ASK_AGAIN.as_millis())
    }

    fn ask_noting<T>(
        &self,
        held: &Held<P>,
        ask: &impl Fn(&Held<P>) -> std::result::Result<T, ModelError>,
    ) -> std::result::Result<T, ModelError> {
        let answer = ask(held);
        let now = self.clock.now_ms();
        match &answer {
            Ok(_) if self.lists => held.standing.listed(now),
            Ok(_) => held.standing.answered(now),
            Err(error) if is_sign_in_turned_away(error) => {
                if held.standing.refused(error, now, self.lists) {
                    self.tell("sign_in_refused", &held.name, &error.to_string());
                }
            }
            Err(_) => {}
        }
        answer
    }

    /// What `ask` gets from the first sign-in or, while that one is turned away, from the second.
    /// The first is asked again once a minute, and used from when it works. When neither helps,
    /// the first counts as refused, so a turn waits as it does with one sign-in.
    pub(crate) fn ask<T>(
        &self,
        ask: impl Fn(&P) -> std::result::Result<T, ModelError>,
    ) -> std::result::Result<T, ModelError> {
        self.ask_with_sign_in(|held| ask(&held.with))
    }

    pub(crate) fn ask_named<T>(
        &self,
        ask: impl Fn(&P, &str) -> std::result::Result<T, ModelError>,
    ) -> std::result::Result<T, ModelError> {
        self.ask_with_sign_in(|held| ask(&held.with, &held.name))
    }

    fn ask_with_sign_in<T>(
        &self,
        ask: impl Fn(&Held<P>) -> std::result::Result<T, ModelError>,
    ) -> std::result::Result<T, ModelError> {
        // Only an answer, or an error the request itself caused, may end the turn. A second that is
        // out of quota or unavailable must leave it no worse off than having none.
        let ask_second = |second: &Held<P>| match self.ask_noting(second, &ask) {
            Err(error) if !is_about_the_request(&error) => {
                self.tell("second_sign_in_no_help", &second.name, &error.to_string());
                None
            }
            answer => Some(answer),
        };
        let second_first = self.first_refused_lately();
        if second_first
            && let Some(second) = self.second()
            && let Some(answer) = ask_second(&second)
        {
            return answer;
        }
        let answer = self.ask_noting(&self.first, &ask);
        let Some(error) = answer.as_ref().err().filter(|e| is_sign_in_turned_away(e)) else {
            return answer;
        };
        let Some(second) = self.second() else {
            return answer;
        };
        if !second_first && let Some(stood_in) = ask_second(&second) {
            return stood_in;
        }
        Err(match error {
            ModelError::SignInRefused { .. } => error.clone(),
            no_access => ModelError::SignInRefused {
                provider: None,
                why: no_access.to_string(),
            },
        })
    }
}

/// Whether the request itself caused `error`, which then says nothing about the next one.
pub(crate) fn is_about_the_request(error: &ModelError) -> bool {
    matches!(
        error,
        ModelError::Refused(_)
            | ModelError::ContextOverflow(_)
            | ModelError::InvalidRequest(_)
            | ModelError::Cancelled
    )
}

impl SignedIn<ProviderSettings> {
    /// Notes that what is asked is the model listing, which spends no model allowance and proves
    /// only that GitHub takes the sign-in.
    pub(crate) fn listing(mut self) -> Self {
        self.lists = true;
        self
    }

    /// Asks `list` with both sign-ins, when the agent holds two: the credential manager then knows
    /// how each was taken. Returns what kind of token each is, whether the second is the first one
    /// again and, for one that gave no answer either way, why.
    pub(crate) fn check_both(
        &self,
        list: impl Fn(&ProviderSettings) -> std::result::Result<(), ModelError>,
    ) -> Option<Vec<Value>> {
        let check = |held: &Held<ProviderSettings>| {
            let answer = self.ask_noting(held, &|h| list(&h.with));
            let unchecked = answer.err().filter(|e| !is_sign_in_turned_away(e));
            json!({
                "credential": held.name,
                "kind": token_kind(&held.with),
                "unchecked": unchecked.map(|e| self.creds.redact(&e.to_string())),
            })
        };
        // Whether there is a second is unknown when the store can't be read, and custody says so.
        let second = self.look_up_second().ok()??;
        let mut both = vec![check(&self.first), check(&second)];
        let token = |held: &Held<ProviderSettings>| match &held.with {
            ProviderSettings::Copilot(config) => Some(config.credential_token().to_string()),
            _ => None,
        };
        both[1]["same_token"] = json!(token(&self.first) == token(&second));
        Some(both)
    }

    /// When each sign-in that is a personal access token ends: `ends_ms`, or `unknown` with why.
    /// The other kinds have no end date to read, and one that GitHub refuses has ended already.
    pub(crate) fn ends(&self, transport: &dyn HttpTransport) -> Vec<Value> {
        let second = self.look_up_second().ok().flatten();
        let ends = |held: &Held<ProviderSettings>| {
            let ProviderSettings::Copilot(config) = &held.with else {
                return None;
            };
            token_kind(&held.with).filter(|kind| kind.ends_with("personal access token"))?;
            let end = match token_end(config, transport) {
                _ if !matches!(config.auth, CopilotAuth::GitHubToken { .. }) => {
                    Err("it has a base_url of its own, so GitHub wasn't asked".into())
                }
                Err(refused) if is_sign_in_turned_away(&refused) => return None,
                Err(error) => Err(self.creds.redact(&error.to_string())),
                Ok(said) => read_end(said.as_deref(), self.clock.now_ms()),
            };
            Some(json!({
                "credential": held.name,
                "ends_ms": end.as_ref().ok(),
                "unknown": end.err(),
            }))
        };
        let held = [Some(&self.first), second.as_deref()];
        held.into_iter().flatten().filter_map(ends).collect()
    }
}

// 10 min: second-sign-in lane 2026-12-25, above the one minute that GitHub's false readings were away
// (<https://github.com/orgs/community/discussions/172213>); guess.
const TOO_NEAR_TO_BELIEVE_MS: u64 = 10 * 60_000;

/// GitHub's end date for a token, such as `2027-01-20 08:00:00 UTC` or with an offset like `-0800`.
/// One that is minutes away is a reading GitHub is known to get wrong. If it is right, doctor has
/// warned for days.
fn read_end(said: Option<&str>, now_ms: u64) -> std::result::Result<u64, String> {
    let said = said.ok_or("GitHub gave no end date, so it has none or GitHub left it out")?;
    let numeric = said.trim().replace("UTC", "+0000");
    let end = jiff::Timestamp::strptime("%Y-%m-%d %H:%M:%S %z", numeric)
        .ok()
        .and_then(|at| u64::try_from(at.as_millisecond()).ok())
        .ok_or("GitHub's end date couldn't be read")?;
    if end < now_ms + TOO_NEAR_TO_BELIEVE_MS {
        return Err(format!(
            "GitHub said {said}, and it can be wrong when it gives a time that near"
        ));
    }
    Ok(end)
}

/// What kind of GitHub token a Copilot sign-in is, by its public prefix
/// (<https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/about-authentication-to-github#githubs-token-formats>).
fn token_kind(settings: &ProviderSettings) -> Option<&'static str> {
    let ProviderSettings::Copilot(config) = settings else {
        return None;
    };
    let token = config.credential_token();
    [
        ("gho_", "OAuth app token"),
        ("ghu_", "GitHub App user token"),
        ("ghp_", "classic personal access token"),
        ("github_pat_", "fine-grained personal access token"),
    ]
    .into_iter()
    .find_map(|(prefix, kind)| token.starts_with(prefix).then_some(kind))
}

impl ModelExecutor for SignedIn<Box<dyn ModelExecutor>> {
    fn cached_token_expiry_ms(&self) -> Option<u64> {
        if self.first_refused_lately() {
            let second = self.second.lock().ok()?;
            if let Some(Some(second)) = &*second {
                return second.with.cached_token_expiry_ms();
            }
        }
        self.first.with.cached_token_expiry_ms()
    }

    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> std::result::Result<ModelStream, ModelError> {
        self.ask_named(|model, account| model.complete(request, &cancel.for_provider(account)))
    }
}
