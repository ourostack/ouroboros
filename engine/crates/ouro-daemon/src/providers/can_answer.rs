//! Whether the agent can answer a new message now, for `GET /v1/status`. It goes by how the
//! outward lane took its last model call, fallbacks included, so reading it asks no model.

use crate::credentials::is_copilot;
use crate::signed_in::is_about_the_request;
use ouro_core::{ModelError, NotYet};
use ouro_providers::is_sign_in_turned_away;
use serde_json::{Value, json};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// What is known of the outward lane as `agent.json` and the stored credentials have it now. A lane
/// that changes starts a new one.
#[derive(Default)]
pub(crate) struct CanAnswer(Mutex<Option<Known>>);

enum Known {
    Yes,
    No(SignedOut),
}

struct SignedOut {
    provider: String,
    why: String,
    since_ms: u64,
    last_ms: u64,
    /// The credential couldn't be read, so nobody knows yet whether it works.
    unread: bool,
}

impl CanAnswer {
    fn known(&self) -> MutexGuard<'_, Option<Known>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes how a model call on the lane went. `asked` is the lane's own provider, for a refusal
    /// that names none.
    pub(crate) fn heard(&self, refused: Option<&ModelError>, asked: &str, now_ms: u64) {
        match refused {
            None => *self.known() = Some(Known::Yes),
            Some(ModelError::SignInRefused { provider, why }) => {
                self.signed_out(provider.as_deref().unwrap_or(asked), why, false, now_ms);
            }
            Some(ModelError::SignInMissing { provider, why }) => {
                self.signed_out(provider, why, false, now_ms);
            }
            // Copilot's "not licensed" and "not authorized". They name no provider, and from a
            // fallback they don't say that the lane's own is lost.
            Some(error) if is_copilot(asked) && is_sign_in_turned_away(error) => {
                self.signed_out(asked, &error.to_string(), false, now_ms);
            }
            Some(error) if is_about_the_request(error) => {}
            // An outage may be over by now, and only another call would tell.
            Some(_) => *self.known() = None,
        }
    }

    /// Notes whether the lane's credential can be read yet, or with `None` that nobody looks now.
    pub(crate) fn looked(&self, unread: Option<&NotYet>, now_ms: u64) {
        if let Some(NotYet { provider, why }) = unread {
            return self.signed_out(provider, why, true, now_ms);
        }
        self.known()
            .take_if(|known| matches!(known, Known::No(out) if out.unread));
    }

    fn signed_out(&self, provider: &str, why: &str, unread: bool, now_ms: u64) {
        let mut known = self.known();
        let since_ms = match &*known {
            Some(Known::No(out)) if out.unread == unread => out.since_ms,
            _ => now_ms,
        };
        *known = Some(Known::No(SignedOut {
            provider: provider.into(),
            why: why.into(),
            since_ms,
            last_ms: now_ms,
            unread,
        }));
    }

    /// Whether the agent can't answer until somebody signs it in again.
    pub(crate) fn needs_sign_in(&self) -> bool {
        matches!(&*self.known(), Some(Known::No(out)) if !out.unread)
    }

    /// Status's `can_answer` (`null` while nobody knows) and `cannot_answer`, the reason for a no.
    pub(crate) fn told(&self, now_ms: u64, redact: impl Fn(&str) -> String) -> (Value, Value) {
        match &*self.known() {
            None => (Value::Null, Value::Null),
            Some(Known::Yes) => (json!(true), Value::Null),
            Some(Known::No(out)) => (
                json!(false),
                json!({
                    "reason": if out.unread { "credential_store" } else { "sign_in" },
                    "provider": out.provider,
                    "why": redact(&out.why),
                    "for_ms": now_ms.saturating_sub(out.since_ms),
                    "last_ms_ago": now_ms.saturating_sub(out.last_ms),
                }),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(known: &CanAnswer, now_ms: u64) -> (Value, Value) {
        known.told(now_ms, |why| why.replace("gho_secret", "[hidden]"))
    }

    fn refused(provider: Option<&str>) -> ModelError {
        ModelError::SignInRefused {
            provider: provider.map(Into::into),
            why: "HTTP 401 for gho_secret".into(),
        }
    }

    #[test]
    fn it_goes_by_the_last_call_that_says_something_about_the_next() {
        let known = CanAnswer::default();
        assert_eq!(told(&known, 0), (Value::Null, Value::Null));

        known.heard(None, "github-copilot", 1);
        assert_eq!(told(&known, 1), (json!(true), Value::Null));
        // The next message may be fine.
        known.heard(Some(&ModelError::ContextOverflow("long".into())), "p", 2);
        known.heard(Some(&ModelError::Cancelled), "p", 2);
        assert_eq!(told(&known, 2).0, true);

        known.heard(Some(&refused(None)), "github-copilot", 10);
        known.heard(Some(&refused(None)), "github-copilot", 30);
        assert_eq!(
            told(&known, 35),
            (
                json!(false),
                json!({"reason": "sign_in", "provider": "github-copilot",
                    "why": "HTTP 401 for [hidden]", "for_ms": 25, "last_ms_ago": 5})
            )
        );
        known.heard(Some(&refused(Some("anthropic"))), "github-copilot", 40);
        assert_eq!(told(&known, 40).1["provider"], "anthropic");

        known.heard(Some(&ModelError::Unavailable("down".into())), "p", 50);
        assert_eq!(told(&known, 50).0, Value::Null, "it may be back");

        let missing = ModelError::SignInMissing {
            provider: "minimax".into(),
            why: "none is stored".into(),
        };
        known.heard(Some(&missing), "p", 60);
        assert_eq!(told(&known, 60).1["provider"], "minimax");

        let unlicensed =
            "authorization rejected (HTTP 403): unauthorized: not licensed to use Copilot";
        known.heard(
            Some(&ModelError::Invalid(unlicensed.into())),
            "github-copilot",
            70,
        );
        assert_eq!(told(&known, 70).1["reason"], "sign_in");
        assert_eq!(told(&known, 70).1["provider"], "github-copilot");
        known.heard(
            Some(&ModelError::Invalid(unlicensed.into())),
            "anthropic",
            80,
        );
        assert_eq!(
            told(&known, 80).0,
            Value::Null,
            "a fallback's, after an outage"
        );
    }

    #[test]
    fn a_locked_store_is_told_until_it_opens() {
        let known = CanAnswer::default();
        let locked = NotYet {
            provider: "github-copilot".into(),
            why: "the vault is locked".into(),
        };
        known.looked(Some(&locked), 5);
        known.looked(Some(&locked), 9);
        let (can, cannot) = told(&known, 9);
        assert_eq!(can, false);
        assert_eq!(cannot["reason"], "credential_store");
        assert_eq!(cannot["for_ms"], 4);
        assert!(!known.needs_sign_in(), "opening the store may be enough");
        known.looked(None, 10);
        assert_eq!(told(&known, 10).0, Value::Null);

        // Reading a credential doesn't show that its provider takes it.
        known.heard(Some(&refused(None)), "github-copilot", 11);
        known.looked(None, 12);
        assert_eq!(told(&known, 12).1["reason"], "sign_in");
        assert!(known.needs_sign_in());
        known.heard(None, "github-copilot", 13);
        assert!(!known.needs_sign_in());
    }
}
