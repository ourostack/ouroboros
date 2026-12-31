//! Tells a turn that its lane's own model is out and a backup model is answering it. Without
//! this the agent finds out only when someone notices how it writes.

use crate::models::write_atomically;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::{AnsweredBy, Clock, ModelError, OnBackup, Reached, StandIn};
use ouro_providers::is_sign_in_turned_away;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Where a bundle's `state/` keeps the outages the agent has been told it may mention, by the
/// `provider/model` that was out.
pub const TOLD_FILE: &str = "backup-model-told.json";

/// After the model came back, how soon a new outage may be mentioned again, so one that comes and
/// goes is said once.
// 24 h: `NOTICE_INTERVAL_MS` of v1's fallback notice (commit 3f17ee93e), a guess carried over.
const AGAIN_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Serialize, Deserialize)]
struct Told {
    told_ms: u64,
    /// The model has answered since.
    over: bool,
}

type AllTold = BTreeMap<String, Told>;

/// What a backup did in the answer that hasn't ended yet.
struct StoodIn {
    /// The model it stood in for.
    main: String,
    /// It wrote some of the answer's text itself.
    wrote: bool,
    /// `main` has answered since.
    back: bool,
}

/// One turn's [`OnBackup`].
pub(crate) struct Notice {
    path: PathBuf,
    /// This turn answers someone the agent may mention it to.
    family: bool,
    clock: Arc<dyn Clock>,
    sink: Arc<dyn TelemetrySink>,
    /// Whether this turn may mention it, settled by its first step on a backup.
    may_mention: Mutex<Option<bool>>,
    stood_in: Mutex<Option<StoodIn>>,
}

impl Notice {
    pub(crate) fn new(
        root: &Path,
        family: bool,
        clock: Arc<dyn Clock>,
        sink: Arc<dyn TelemetrySink>,
    ) -> Self {
        Self {
            path: root.join("state").join(TOLD_FILE),
            family,
            clock,
            sink,
            may_mention: Mutex::new(None),
            stood_in: Mutex::new(None),
        }
    }

    fn read(&self) -> AllTold {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn write(&self, told: &AllTold) {
        let written = serde_json::to_string_pretty(told)
            .map_err(|e| e.to_string())
            .and_then(|text| {
                let dir = self.path.parent().unwrap_or(&self.path);
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
                write_atomically(&self.path, &text)
            });
        if let Err(e) = written {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "backup_model_told_unsaved",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("error", e),
            );
        }
    }

    fn may_mention(&self, main: &str) -> bool {
        let now = self.clock.now_ms();
        *lock(&self.may_mention).get_or_insert_with(|| {
            self.family
                && self
                    .read()
                    .get(main)
                    .is_none_or(|t| t.over && now.saturating_sub(t.told_ms) >= AGAIN_MS)
        })
    }
}

impl OnBackup for Notice {
    fn standing_in(&self, stand_in: &StandIn) -> Option<String> {
        let (main, _) = stand_in.out.first()?;
        let out: Vec<String> = stand_in
            .out
            .iter()
            .map(|(model, why)| format!("{model} ({})", cause(why)))
            .collect();
        let mention = if self.may_mention(main) {
            "If you're writing to them and haven't said so yet in this turn, you can mention it \
             once, in one short line of your own words."
        } else {
            "No need to bring it up; if someone asks, say so plainly."
        };
        Some(format!(
            "[harness: backup model] {} is answering this step in place of your own model. Out: \
             {}. {mention}",
            stand_in.backup,
            out.join(", "),
        ))
    }

    fn answered(&self, main: &str, by: AnsweredBy) {
        let mut stood_in = lock(&self.stood_in);
        if by != AnsweredBy::Main {
            let wrote = by == AnsweredBy::BackupText || stood_in.as_ref().is_some_and(|s| s.wrote);
            *stood_in = Some(StoodIn {
                main: main.to_string(),
                wrote,
                back: false,
            });
            return;
        }
        if let Some(stood_in) = stood_in.as_mut() {
            stood_in.back = true;
        }
        drop(stood_in);
        let mut told = self.read();
        if let Some(t) = told.get_mut(main).filter(|t| !t.over) {
            t.over = true;
            self.write(&told);
        }
    }

    /// The mention counts as made once a backup's own words reached them. Two chats that start at
    /// once may both make it.
    fn answer_ended(&self, reached: Reached) {
        let stood_in = {
            let mut stood_in = lock(&self.stood_in);
            // Only the main model's words reached them; the backup's still may.
            let mains = |s: &StoodIn| match reached {
                Reached::Text => !s.wrote,
                Reached::Message => s.back,
                Reached::Nothing => false,
            };
            if stood_in.as_ref().is_some_and(mains) {
                return;
            }
            stood_in.take()
        };
        let Some(StoodIn { main, back, .. }) = stood_in.filter(|_| reached != Reached::Nothing)
        else {
            return;
        };
        let mut told = self.read();
        if !self.may_mention(&main) || told.get(&main).is_some_and(|t| !t.over) {
            return;
        }
        let told_ms = self.clock.now_ms();
        told.insert(
            main,
            Told {
                told_ms,
                over: back,
            },
        );
        self.write(&told);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why a model didn't answer, in words that quote nothing the provider sent.
fn cause(why: &ModelError) -> &'static str {
    match why {
        why if is_sign_in_turned_away(why) => "it refused the sign-in",
        ModelError::QuotaExhausted(_) => "no quota left",
        ModelError::RateLimited { .. } => "rate limited",
        ModelError::UnsupportedModel(_) => "not offered any more",
        // Also a rate limit on the sign-in's exchange, so it can't say which.
        ModelError::Unavailable(_) => "not available right now",
        ModelError::Unreachable(_) => "not reachable",
        _ => "it could not answer",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::ManualClock;
    use ouro_core::telemetry::NullSink;

    /// One turn's answers, each by who wrote its parts and what then reached them, and what is
    /// recorded after it: nothing, or whether the outage is over.
    fn recorded(answers: &[(&[AnsweredBy], &[Reached])]) -> Option<bool> {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let notice = Notice::new(dir.path(), true, clock, Arc::new(NullSink));
        for (parts, reached) in answers {
            parts
                .iter()
                .for_each(|by| notice.answered("first/big", *by));
            reached.iter().for_each(|r| notice.answer_ended(*r));
        }
        notice.read().get("first/big").map(|t| t.over)
    }

    #[test]
    fn a_model_that_answered_that_it_is_busy_is_not_called_unreachable() {
        let limited = "Copilot token exchange failed: GitHub is limiting requests";
        let busy = ModelError::Unavailable(limited.into());
        assert_eq!(cause(&busy), "not available right now");
        assert_eq!(cause(&ModelError::Unreachable("x".into())), "not reachable");
        let retry_after_ms = None;
        assert_eq!(
            cause(&ModelError::RateLimited { retry_after_ms }),
            "rate limited"
        );
    }

    #[test]
    fn fabricated_older_responder_hears_the_real_notice_without_marking_main_healthy() {
        use ouro_core::{
            BackupOutage, BackupTeller, CancelToken, Message, ModelExecutor, ModelFallback,
            ModelRequest, ModelStream, collect_response,
        };
        use ouro_providers::{FailoverChain, FailoverEntry};

        struct Capture(Mutex<Vec<ModelRequest>>);
        impl ModelExecutor for Capture {
            fn complete(
                &self,
                request: &ModelRequest,
                _: &CancelToken,
            ) -> Result<ModelStream, ModelError> {
                lock(&self.0).push(request.clone());
                Ok(Box::new(
                    [
                        Ok(ouro_core::ModelEvent::TextDelta("Synthetic answer.".into())),
                        Ok(ouro_core::ModelEvent::Stop(ouro_core::StopReason::EndTurn)),
                    ]
                    .into_iter(),
                ))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let sink = Arc::new(NullSink);
        let notice = Arc::new(Notice::new(dir.path(), true, clock.clone(), sink.clone()));
        notice.answered("primary/main", AnsweredBy::BackupText);
        notice.answer_ended(Reached::Text);
        let before = std::fs::read(&notice.path).unwrap();
        let notice = Arc::new(Notice::new(dir.path(), true, clock.clone(), sink.clone()));
        let model = Arc::new(Capture(Mutex::default()));
        let chain = FailoverChain::new(
            "outward",
            vec![FailoverEntry::new(
                "outward",
                "secondary",
                "newer",
                model.clone(),
            )],
            sink,
            clock,
        )
        .unwrap();
        let mut request = ModelRequest::new(
            "outward",
            "main",
            vec![Message::user_text("Synthetic status.")],
        );
        request.on_backup = Some(BackupTeller(notice.clone()));
        request.fallback = Some(ModelFallback {
            from: "newer".into(),
            to: "older".into(),
            answered: false,
            backup_outage: Some(Arc::new(BackupOutage {
                backup: "secondary/newer".into(),
                out: vec![(
                    "primary/main".into(),
                    ModelError::Unreachable("private synthetic detail".into()),
                )],
            })),
        });
        let original = request.clone();
        let response =
            collect_response(chain.complete(&request, &CancelToken::new()).unwrap()).unwrap();
        assert_eq!(response.text(), "Synthetic answer.");
        let sent = lock(&model.0);
        let note = sent[0].messages.last().unwrap().text();
        assert_eq!(
            note,
            "Synthetic status.[harness: backup model] secondary/older is answering this step in place of your own model. Out: primary/main (not reachable). No need to bring it up; if someone asks, say so plainly."
        );
        assert!(!note.contains("private synthetic detail"));
        assert_eq!(request, original);
        notice.answer_ended(Reached::Text);
        assert_eq!(std::fs::read(&notice.path).unwrap(), before);
        assert!(!notice.read()["primary/main"].over);
    }

    #[test]
    fn only_a_backups_own_words_count_as_the_mention() {
        use AnsweredBy::{BackupText, BackupTool, Main};
        use Reached::{Message, Nothing, Text};
        assert_eq!(recorded(&[(&[BackupText], &[Text])]), Some(false));
        assert_eq!(recorded(&[(&[BackupTool], &[Message])]), Some(false));
        let quiet_then_main: [(&[_], &[_]); 2] = [(&[BackupText], &[Nothing]), (&[Main], &[Text])];
        assert_eq!(recorded(&quiet_then_main), None);
        assert_eq!(
            recorded(&[(&[Main], &[Text]), (&[BackupTool], &[Nothing])]),
            None
        );
        assert_eq!(
            recorded(&[(&[BackupText], &[Text]), (&[Main], &[Text])]),
            Some(true)
        );
        // The main model's words were shown before it broke off and the backup used a tool.
        assert_eq!(recorded(&[(&[BackupTool], &[Text, Nothing])]), None);
        assert_eq!(recorded(&[(&[BackupTool], &[Text, Message])]), Some(false));
        // The backup's words were cut off, and the main model finished them.
        assert_eq!(recorded(&[(&[BackupText, Main], &[Text])]), Some(true));
        // The backup's words were cut off unseen, and the main model sent a message of its own.
        assert_eq!(recorded(&[(&[BackupText, Main], &[Message])]), None);
    }
}
