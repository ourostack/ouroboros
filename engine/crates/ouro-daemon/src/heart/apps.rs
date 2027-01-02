//! The agent's own apps, such as a page of its own that people talk to it through. An app isn't a
//! sense: no messages come and go through a sense of its own. So it says by itself, over and over,
//! whether it works (`POST /v1/apps/{name}`), and what it said counts for as long as a copy's note
//! does ([`SILENT`]).

use super::copies::{FORGOTTEN, SILENT};
use crate::Daemon;
use crate::nerves::sense_checks::reaches_people;
use crate::recent_exchange::one_line;
use ouro_core::telemetry::{Level, TelemetryEvent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Why an app that stopped saying anything doesn't count.
pub const APP_QUIET: &str = "nothing has said lately that it works";
/// The same while the daemon has just started. It ends by itself: the app says something, or this
/// becomes [`APP_QUIET`].
pub const APP_NOT_YET: &str = "nothing has said since the restart that it works";

/// What is known of one app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct App {
    pub works: bool,
    /// Why it doesn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

impl App {
    pub fn works() -> Self {
        let works = true;
        Self { works, why: None }
    }

    pub fn fails(why: impl Into<String>) -> Self {
        Self {
            works: false,
            why: Some(why.into()),
        }
    }
}

/// What each app last said. By a clock that only runs forward, because a small computer can start
/// with the wrong time and correct it later.
pub struct Apps {
    began: Instant,
    said: Mutex<BTreeMap<String, (Instant, App)>>,
}

impl Default for Apps {
    fn default() -> Self {
        Self {
            began: Instant::now(),
            said: Mutex::default(),
        }
    }
}

impl Apps {
    /// Takes in what `name` says of itself. Whether that is news.
    pub fn say(&self, name: &str, app: App, now: Instant) -> bool {
        let old = self.lock().insert(name.to_string(), (now, app.clone()));
        old.is_none_or(|(at, old)| old != app || quiet(at, now))
    }

    /// How each app is at `now`. One that has said nothing for [`FORGOTTEN`] was taken away.
    pub fn seen(&self, now: Instant) -> BTreeMap<String, App> {
        let mut said = self.lock();
        said.retain(|_, (at, _)| since(*at, now) < Duration::from_millis(FORGOTTEN));
        let each = said.iter().map(|(name, (at, app))| {
            let app = match quiet(*at, now) {
                true => App::fails(APP_QUIET),
                false => app.clone(),
            };
            (name.clone(), app)
        });
        each.collect()
    }

    /// An app may not have had the time to say anything yet.
    pub fn just_started(&self, now: Instant) -> bool {
        !quiet(self.began, now)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, (Instant, App)>> {
        self.said
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Daemon {
    /// Takes in what an app says of itself: the reply to `POST /v1/apps/{name}`, or the error's
    /// code and words.
    pub(crate) fn app_says(
        &self,
        name: &str,
        body: &Value,
    ) -> Result<Value, (&'static str, String)> {
        let name = one_line(&self.redactor().redact(name));
        if name.is_empty() {
            return Err(("invalid_app", "the app needs a name".into()));
        }
        let senses = &self.bundle().agent.senses;
        if reaches_people(&name.to_lowercase())
            || senses.keys().any(|id| id.eq_ignore_ascii_case(&name))
        {
            let why = format!("`{name}` is a sense, and a sense's own connection says how it is");
            return Err(("is_a_sense", why));
        }
        let why = body["why"].as_str().map(|why| {
            // told: what it is cut with ends in a mark.
            one_line(&self.redactor().redact(why))
        });
        let app = match (body["works"].as_bool(), why.filter(|why| !why.is_empty())) {
            (Some(true), None) => App::works(),
            (Some(false), Some(why)) => App::fails(why),
            _ => {
                let why = "say `{\"works\": true}`, or `{\"works\": false, \"why\": \"…\"}` with what is wrong";
                return Err(("invalid_app", why.into()));
            }
        };
        let clock = self.clock();
        if self.apps().say(&name, app.clone(), clock.instant()) {
            self.telemetry_sink().emit(
                TelemetryEvent::new("control", "app_says", Level::Info, clock.now_ms())
                    .attr("app", name.as_str())
                    .attr("works", app.works)
                    .attr("why", app.why.as_deref().unwrap_or_default()),
            );
        }
        Ok(json!({"ok": true, "app": name, "works": app.works, "counts_for_s": SILENT / 1000}))
    }
}

fn since(at: Instant, now: Instant) -> Duration {
    now.saturating_duration_since(at)
}

fn quiet(at: Instant, now: Instant) -> bool {
    since(at, now) >= Duration::from_millis(SILENT)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn what_an_app_says_counts_for_a_while_and_is_forgotten_after_a_week() {
        let (apps, t0) = (Apps::default(), Instant::now());
        let after = |ms: u64| t0 + Duration::from_millis(ms);
        assert!(apps.say("Porch", App::works(), t0));
        assert!(!apps.say("Porch", App::works(), t0));
        assert!(apps.seen(after(SILENT - 1))["Porch"].works);
        assert_eq!(apps.seen(after(SILENT))["Porch"], App::fails(APP_QUIET));
        // Back after a silence is news, and so is a fault.
        assert!(apps.say("Porch", App::works(), after(SILENT)));
        assert!(apps.say("Porch", App::fails("no page"), after(SILENT)));
        assert_eq!(apps.seen(after(SILENT))["Porch"], App::fails("no page"));
        assert!(apps.seen(after(SILENT + FORGOTTEN)).is_empty());
    }

    #[test]
    fn a_start_is_over_when_an_app_would_have_gone_quiet() {
        let apps = Apps::default();
        assert!(apps.just_started(apps.began));
        assert!(!apps.just_started(apps.began + Duration::from_millis(SILENT)));
    }
}
