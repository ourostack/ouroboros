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
use zeroize::Zeroizing;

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
    /// An agent that holds only the second sign-in uses that one, also when turns that
    /// wait look for the first in a vault that is slow or fails.
    pub(crate) fn new(
        provider: &str,
        creds: &Arc<CredentialManager>,
        lookup: &CredentialLookup,
        ctx: &BuildContext,
        make: impl Fn(ProviderSettings) -> P + Send + Sync + 'static,
    ) -> Result<Self> {
        let make: Make<P> = Box::new(make);
        let (first, second) = match hold(creds, provider, lookup, &make) {
            Err(error)
                if is_copilot(provider)
                    && (matches!(error, DaemonError::CredentialRequired { .. })
                        || creds.vault_look(provider).is_some()) =>
            {
                let only = hold(creds, SECOND_COPILOT, &CredentialLookup::default(), &make);
                (only.map_err(|_| error)?, Some(None))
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

    /// Whether the store can't say if there is a second.
    pub(crate) fn second_unread(&self) -> bool {
        self.look_up_second().is_err()
    }

    fn second(&self) -> Option<Arc<Held<P>>> {
        self.look_up_second().unwrap_or_else(|error| {
            let now = self.clock.now_ms();
            if self.creds.unread_is_news(SECOND_COPILOT, ASK_AGAIN, now) {
                self.tell("second_sign_in_unread", SECOND_COPILOT, &error.to_string());
            }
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
        ask: &impl Fn(&str, &P) -> std::result::Result<T, ModelError>,
    ) -> std::result::Result<T, ModelError> {
        let answer = ask(&held.name, &held.with);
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
        self.ask_named(|_, with| ask(with))
    }

    /// [`Self::ask`], telling `ask` the name of the sign-in it is given.
    pub(crate) fn ask_named<T>(
        &self,
        ask: impl Fn(&str, &P) -> std::result::Result<T, ModelError>,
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
            | ModelError::RefusedForNow { .. }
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
            let answer = self.ask_noting(held, &|_, with| list(with));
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

    /// When the sign-in of `settings` ends, if it is a personal access token: `Ok(None)` when GitHub
    /// gives no date, `Err` with why it can't be told. `None` for the other kinds, which have no end
    /// date to read, and for one that GitHub refuses, which has ended already.
    fn end_of(
        &self,
        settings: &ProviderSettings,
        transport: &dyn HttpTransport,
    ) -> Option<std::result::Result<Option<u64>, String>> {
        let ProviderSettings::Copilot(config) = settings else {
            return None;
        };
        token_kind(settings).filter(|kind| kind.ends_with(PERSONAL))?;
        Some(match token_end(config, transport) {
            _ if !matches!(config.auth, CopilotAuth::GitHubToken { .. }) => {
                Err("it has a base_url of its own, so GitHub wasn't asked".into())
            }
            Err(refused) if is_sign_in_turned_away(&refused) => return None,
            Err(error) => Err(self.creds.redact(&error.to_string())),
            Ok(None) => Ok(None),
            Ok(Some(said)) => read_end(&said, self.clock.now_ms()).map(Some),
        })
    }

    /// `of` for each sign-in the agent holds, leaving out what it has nothing to say about.
    fn each(&self, of: impl Fn(&Held<ProviderSettings>) -> Option<Value>) -> Vec<Value> {
        let second = self.look_up_second().ok().flatten();
        let held = [Some(&self.first), second.as_deref()];
        held.into_iter().flatten().filter_map(of).collect()
    }

    /// When each sign-in that is a personal access token ends: `ends_ms`, or `unknown` with why.
    pub(crate) fn ends(&self, transport: &dyn HttpTransport) -> Vec<Value> {
        self.each(|held| {
            let end = self.end_of(&held.with, transport)?.and_then(|end| {
                end.ok_or_else(|| {
                    "GitHub gave no end date, so it has none or GitHub left it out".into()
                })
            });
            Some(json!({
                "credential": held.name,
                "ends_ms": end.as_ref().ok(),
                "unknown": end.err(),
            }))
        })
    }

    /// The sign-ins that are no personal access token, so no date can be read for them: `none` when
    /// that kind has no end date, and `why`.
    pub(crate) fn undated(&self) -> Vec<Value> {
        self.each(|held| {
            let kind = token_kind(&held.with);
            let (none, why) = match kind {
                Some(kind) if kind.ends_with(PERSONAL) => return None,
                // <https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/token-expiration-and-revocation>
                Some(OAUTH) => (true, "GitHub ends one that goes unused for a year"),
                _ => (false, "its kind of token doesn't say"),
            };
            Some(json!({"credential": held.name, "none": none, "why": why}))
        })
    }

    /// For each sign-in that ends within `soon_ms`, the other token the agent's vault holds for it,
    /// when that one lasts longer and `list` gets an answer with it: someone may have signed in
    /// again on another machine. With `take` it replaces this machine's copy. Returns a receipt for
    /// each that was taken, could be taken or failed.
    pub(crate) fn renew(
        &self,
        transport: &dyn HttpTransport,
        soon_ms: u64,
        take: bool,
        list: impl Fn(&ProviderSettings) -> std::result::Result<(), ModelError>,
    ) -> Vec<Value> {
        let until = self.clock.now_ms().saturating_add(soon_ms);
        self.each(|held| {
            let ends = self.end_of(&held.with, transport)?.ok()??;
            if ends > until {
                return None;
            }
            let (ok, did) = match self.newer(held, ends, transport, &list) {
                Ok(None) => return None,
                Ok(Some(lasts)) if !take => (true, lasts),
                Ok(Some(lasts)) => match self.creds.store_from_provider_vault(&held.name, true) {
                    Ok(_) => (true, lasts),
                    Err(error) => (false, error.to_string()),
                },
                Err(why) => (false, why),
            };
            let name = &held.name;
            let did = if ok {
                let took = if take { "took" } else { "would take" };
                format!(
                    "the `{name}` token here ends on {}, so doctor {took} the newer one from the agent's vault: GitHub answers it, and {did}",
                    ouro_arc::format_iso8601_utc(ends)
                )
            } else {
                format!(
                    "couldn't take a newer `{name}` token from the agent's vault: {}",
                    self.creds.redact(&did)
                )
            };
            Some(json!({"credential": name, "ok": ok, "did": did}))
        })
    }

    /// For each sign-in whose copy in the agent's vault GitHub refuses, saves the one here over it
    /// once `list` gets an answer with that. Only a refusal counts: a copy that works, or one that
    /// gave no clear answer, may be the newer one. Without `save` it only says so. Returns a receipt
    /// for each that was saved, could be saved or failed.
    pub(crate) fn mend_vault_copies(
        &self,
        save: bool,
        list: impl Fn(&ProviderSettings) -> std::result::Result<(), ModelError>,
    ) -> Vec<Value> {
        if !self.creds.can_replace_vault_copy() {
            return Vec::new();
        }
        self.each(|held| {
            let name = &held.name;
            let (dead, working) = self.dead_copy(held, &list)?;
            let saved = if save {
                self.creds.replace_dead_vault_copy(name, &dead, &working)
            } else {
                Ok(true)
            };
            let (ok, did) = match saved {
                Ok(true) => {
                    let saves = if save { "saved" } else { "would save" };
                    (true, format!("GitHub refuses the copy in the agent's vault and answers the one here, so doctor {saves} this one over it"))
                }
                // Someone else just saved one, which the next check tries.
                Ok(false) => return None,
                Err(why) => (
                    false,
                    format!(
                        "GitHub refuses the copy in the agent's vault, and doctor couldn't confirm that the working one here was saved over it: {}",
                        self.creds.redact(&why)
                    ),
                ),
            };
            Some(json!({"credential": name, "ok": ok, "did": did}))
        })
    }

    /// The vault's token for `held` if GitHub refuses it, and the credential here as the vault would
    /// keep it, if GitHub answers that.
    fn dead_copy(
        &self,
        held: &Held<ProviderSettings>,
        list: &impl Fn(&ProviderSettings) -> std::result::Result<(), ModelError>,
    ) -> Option<(Zeroizing<String>, Zeroizing<String>)> {
        // As it is stored: refused only with the integration id kept here, it may work elsewhere.
        let kept = self.creds.read_provider_vault(&held.name).ok()??;
        let kept = provider_settings("github-copilot", &kept).ok()?;
        let (ProviderSettings::Copilot(here), ProviderSettings::Copilot(there)) =
            (&held.with, &kept)
        else {
            return None;
        };
        let dead = there.credential_token();
        self.creds.register_redaction(dead);
        if here.credential_token() == dead {
            return None;
        }
        let refused = || matches!(list(&kept), Err(error) if is_sign_in_turned_away(&error));
        if !refused() {
            return None;
        }
        let found = self.creds.resolve(&held.name, &CredentialLookup::default());
        let working = as_the_vault_keeps(&held.name, &found.ok()?.secret);
        list(&provider_settings("github-copilot", &working).ok()?).ok()?;
        // Asked again now that GitHub has answered: one wrong refusal must not cost a good copy.
        refused().then(|| (Zeroizing::new(dead.to_owned()), working))
    }

    /// How long the vault's token for `held` lasts, if it is another one, outlasts `ends` and works.
    fn newer(
        &self,
        held: &Held<ProviderSettings>,
        ends: u64,
        transport: &dyn HttpTransport,
        list: &impl Fn(&ProviderSettings) -> std::result::Result<(), ModelError>,
    ) -> std::result::Result<Option<String>, String> {
        let kept = self.creds.vault_copy(&held.name);
        let Some(kept) = kept.map_err(|error| error.to_string())? else {
            return Ok(None);
        };
        let kept = provider_settings("github-copilot", &kept).map_err(|error| error.to_string())?;
        let (ProviderSettings::Copilot(here), ProviderSettings::Copilot(there)) =
            (&held.with, &kept)
        else {
            return Ok(None);
        };
        self.creds.register_redaction(there.credential_token());
        if here.credential_token() == there.credential_token() {
            return Ok(None);
        }
        let lasts = match self.end_of(&kept, transport) {
            Some(Ok(Some(end))) if end > ends => {
                format!("it ends on {}", ouro_arc::format_iso8601_utc(end))
            }
            Some(Ok(None)) => "GitHub gives no end date for it".into(),
            None if token_kind(&kept).is_some_and(|kind| !kind.ends_with(PERSONAL)) => {
                "it has no end date to read".into()
            }
            // It ends no later, GitHub refuses it, or nothing says how long it lasts.
            _ => return Ok(None),
        };
        match list(&kept) {
            Ok(()) => Ok(Some(lasts)),
            Err(refused) if is_sign_in_turned_away(&refused) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// `secret` without an integration id for the first sign-in, whose vault record has no place for one.
fn as_the_vault_keeps(name: &str, secret: &str) -> Zeroizing<String> {
    match serde_json::from_str::<serde_json::Map<String, Value>>(secret) {
        Ok(mut fields) if is_copilot(name) => {
            fields.remove("integration_id");
            fields.remove("integrationId");
            Zeroizing::new(Value::Object(fields).to_string())
        }
        _ => Zeroizing::new(secret.to_owned()),
    }
}

// 10 min: second-sign-in lane 2026-12-25, above the one minute that GitHub's false readings were away
// (<https://github.com/orgs/community/discussions/172213>); guess.
const TOO_NEAR_TO_BELIEVE_MS: u64 = 10 * 60_000;

/// GitHub's end date for a token, such as `2027-01-20 08:00:00 UTC` or with an offset like `-0800`.
/// One that is minutes away is a reading GitHub is known to get wrong. If it is right, doctor has
/// warned for days.
fn read_end(said: &str, now_ms: u64) -> std::result::Result<u64, String> {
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

const PERSONAL: &str = "personal access token";
const OAUTH: &str = "OAuth app token";

/// What kind of GitHub token a Copilot sign-in is, by its public prefix
/// (<https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/about-authentication-to-github#githubs-token-formats>).
fn token_kind(settings: &ProviderSettings) -> Option<&'static str> {
    let ProviderSettings::Copilot(config) = settings else {
        return None;
    };
    let token = config.credential_token();
    [
        ("gho_", OAUTH),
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
        self.ask_named(|name, model| model.complete(request, &cancel.for_provider(name)))
    }
}
