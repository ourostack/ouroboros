//! Tells a turn that its lane's own model is out and a backup model is answering it. Without
//! this the agent finds out only when someone notices how it writes.

use crate::credentials::CredentialManager;
use crate::models::write_atomically;
use crate::providers::BILLED_BY_USE;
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
static TOLD_MUTATION: Mutex<()> = Mutex::new(());
pub(crate) static VISIBLE_MUTATION: Mutex<()> = Mutex::new(());

#[derive(Clone, Serialize, Deserialize)]
struct Told {
    told_ms: u64,
    /// The model has answered since.
    over: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    other_replies: Vec<String>,
}

type AllTold = BTreeMap<String, Told>;

/// What a backup did in the answer that hasn't ended yet.
#[derive(Clone)]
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
    credentials: Arc<CredentialManager>,
    /// Whether this turn may mention it, settled by its first step on a backup.
    may_mention: Mutex<Option<bool>>,
    stood_in: Mutex<Option<StoodIn>>,
    /// The backup that made the newest step.
    answering: Mutex<Option<String>>,
    text_reaches: bool,
    reply: Mutex<Option<String>>,
    report_to: Option<crate::ReplyTo>,
    store: Option<Arc<ouro_arc::ArcStore>>,
    visibility_started: Mutex<bool>,
}

impl Notice {
    pub(crate) fn new(
        root: &Path,
        family: bool,
        clock: Arc<dyn Clock>,
        sink: Arc<dyn TelemetrySink>,
        credentials: Arc<CredentialManager>,
    ) -> Self {
        Self {
            path: root.join("state").join(TOLD_FILE),
            family,
            clock,
            sink,
            credentials,
            may_mention: Mutex::new(None),
            stood_in: Mutex::new(None),
            answering: Mutex::new(None),
            text_reaches: true,
            reply: Mutex::new(None),
            report_to: None,
            store: None,
            visibility_started: Mutex::new(false),
        }
    }

    pub(crate) fn text_delivery(mut self, reaches: bool, reply: Option<String>) -> Self {
        self.text_reaches = reaches;
        self.reply = Mutex::new(reply);
        self
    }

    pub(crate) fn reporting_to(mut self, to: Option<crate::ReplyTo>) -> Self {
        self.report_to = to;
        self
    }

    pub(crate) fn with_store(mut self, store: Option<Arc<ouro_arc::ArcStore>>) -> Self {
        self.store = store;
        self
    }

    /// Only the matching, not-yet-confirmed final reply loses its credit. Live words and tool
    /// deliveries have no reply key, so a failed final send cannot take those back.
    pub(crate) fn not_sent(root: &Path, reply: &str) -> Result<(), String> {
        Self::update(root, |told| {
            told.retain(|_, t| {
                t.other_replies.retain(|key| key != reply);
                if t.reply.as_deref() == Some(reply) {
                    t.reply = t.other_replies.pop();
                    return t.reply.is_some();
                }
                true
            });
        })
    }

    pub(crate) fn visible(root: &Path, turn: &str) -> Result<(), String> {
        Self::update(root, |told| {
            for t in told.values_mut() {
                if t.reply.iter().chain(&t.other_replies).any(|key| {
                    key.strip_prefix("out:")
                        .and_then(|key| key.rsplit_once(':'))
                        .is_some_and(|(from, _)| from == turn)
                }) {
                    t.reply = None;
                    t.other_replies.clear();
                }
            }
        })
    }

    fn update(root: &Path, change: impl FnOnce(&mut AllTold)) -> Result<(), String> {
        let _mutation = lock(&TOLD_MUTATION);
        let path = root.join("state").join(TOLD_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.to_string()),
        };
        let mut told: AllTold = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        change(&mut told);
        let updated = serde_json::to_string_pretty(&told).map_err(|e| e.to_string())?;
        if updated != text {
            let text = updated;
            write_atomically(&path, &text)?;
        }
        Ok(())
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
    fn messages_sent(&self, calls: &[ouro_core::ToolCall], results: &[ouro_core::ContentBlock]) {
        let Some(to) = &self.report_to else { return };
        let mut sent: Vec<Option<String>> = calls
            .iter()
            .filter(|call| {
                call.name == "send_message"
                    && crate::hands::tools::destination(&call.input).is_ok_and(|destination| {
                        destination.sense == to.sense
                            && destination.conversation_id == to.conversation_id
                    })
                    && call.input["text"]
                        .as_str()
                        .is_some_and(|text| !text.trim().is_empty())
            })
            .filter_map(|call| {
                results.iter().find_map(|result| {
                    if let ouro_core::ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error: false,
                        ..
                    } = result
                        && tool_use_id == &call.id
                        && let Ok(receipt) = serde_json::from_str::<serde_json::Value>(content)
                    {
                        if receipt["delivered"] == true {
                            return Some(None);
                        }
                        if receipt["handed"] == true {
                            return receipt["turn_key"]
                                .as_str()
                                .map(|key| Some(format!("out:{key}:1")));
                        }
                    }
                    None
                })
            })
            .collect();
        if sent.iter().any(Option::is_none) {
            sent = vec![None];
        }
        let credit = lock(&self.stood_in).clone();
        for reply in sent {
            *lock(&self.reply) = reply;
            *lock(&self.stood_in) = credit.clone();
            self.answer_ended(Reached::Message);
        }
    }

    fn standing_in(&self, stand_in: &StandIn) -> Option<String> {
        let (main, _) = stand_in.out.first()?;
        let out: Vec<String> = stand_in
            .out
            .iter()
            .map(|(model, why)| format!("{model} ({})", cause(why)))
            .collect();
        let mention = if !stand_in.beside_answer && self.may_mention(main) {
            "If you're writing to them and haven't said so yet in this turn, you can mention it \
             once, in one short line of your own words."
        } else {
            "No need to bring it up; if someone asks, say so plainly."
        };
        let provider = stand_in.backup.split('/').next().unwrap_or_default();
        let billed = match self.credentials.billed_by_use(provider) {
            true => format!(" {} {BILLED_BY_USE}", stand_in.backup),
            false => String::new(),
        };
        Some(format!(
            "[harness: backup model] {} is answering this step in place of your own model. Out: \
             {}. {mention}{billed}",
            stand_in.backup,
            out.join(", "),
        ))
    }

    fn text_started(&self, prefix_bytes: usize) {
        let mut visibility_started = lock(&self.visibility_started);
        {
            let reply = lock(&self.reply).clone();
            if let (Some(reply), Some(store)) = (&reply, &self.store)
                && let Some((turn, _)) = reply
                    .strip_prefix("out:")
                    .and_then(|key| key.rsplit_once(':'))
            {
                let _visibility = lock(&VISIBLE_MUTATION);
                let snapshot = (|| {
                    if !*visibility_started {
                        store.set_flag(
                            &format!("backup-visible:{turn}"),
                            false,
                            self.clock.now_ms(),
                        )?;
                    }
                    let prefix = format!("backup-prefix:{turn}:");
                    let old = store.flags_with(&prefix)?;
                    let mut flags: Vec<(&str, bool)> =
                        old.iter().map(|key| (key.as_str(), false)).collect();
                    let next = format!("{prefix}{prefix_bytes}");
                    flags.push((&next, true));
                    store.set_flags(&flags, self.clock.now_ms())?;
                    Ok::<_, ouro_arc::ArcError>(())
                })();
                if let Err(error) = snapshot {
                    self.sink.emit(
                        TelemetryEvent::new(
                            "daemon",
                            "backup_model_told_unsaved",
                            Level::Warn,
                            self.clock.now_ms(),
                        )
                        .attr("error", error.to_string()),
                    );
                }
            }
        }
        *visibility_started = true;
    }

    fn answered(&self, main: &str, by: AnsweredBy, model: &str) {
        self.step_made_by((by != AnsweredBy::Main).then_some(model));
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
        let _mutation = lock(&TOLD_MUTATION);
        let mut told = self.read();
        if let Some(t) = told.get_mut(main).filter(|t| !t.over) {
            t.over = true;
            self.write(&told);
        }
    }

    fn step_made_by(&self, backup: Option<&str>) {
        *lock(&self.answering) = backup.map(str::to_string);
    }

    fn answering(&self) -> Option<String> {
        lock(&self.answering).clone()
    }

    /// The mention counts as made once a backup's own words reached them. Two chats that start at
    /// once may both make it.
    fn answer_ended(&self, reached: Reached) {
        let reached = if reached == Reached::Text && !self.text_reaches {
            Reached::Nothing
        } else {
            reached
        };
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
        let _mutation = lock(&TOLD_MUTATION);
        let mut told = self.read();
        let own_reply = lock(&self.reply).clone();
        let mut reply = (reached == Reached::Text || self.report_to.is_some())
            .then(|| own_reply.clone())
            .flatten();
        if let (Some(key), Some(store)) = (&reply, &self.store) {
            let visible = key
                .strip_prefix("out:")
                .and_then(|key| key.rsplit_once(':'))
                .map(|(turn, _)| store.flag(&format!("backup-visible:{turn}")))
                .transpose();
            match visible.and_then(|visible| {
                if visible == Some(true) {
                    Ok(Some(true))
                } else {
                    store
                        .flag(&format!("backup-lost:{key}"))
                        .map(|lost| (!lost).then_some(false))
                }
            }) {
                Ok(None) => return,
                Ok(Some(true)) => reply = None,
                Ok(Some(false)) => {}
                Err(error) => {
                    self.sink.emit(
                        TelemetryEvent::new(
                            "daemon",
                            "backup_model_told_unsaved",
                            Level::Warn,
                            self.clock.now_ms(),
                        )
                        .attr("error", error.to_string()),
                    );
                    return;
                }
            }
        }
        if let Some(t) = told.get_mut(&main).filter(|t| !t.over) {
            let own = own_reply
                .as_ref()
                .is_some_and(|key| t.reply.as_ref() == Some(key) || t.other_replies.contains(key));
            if t.reply.is_some() && (own || self.may_mention(&main)) {
                if let Some(reply) = reply {
                    if t.reply.as_ref() != Some(&reply) && !t.other_replies.contains(&reply) {
                        t.other_replies.push(reply);
                    }
                } else {
                    t.reply = None;
                    t.other_replies.clear();
                }
                self.write(&told);
            }
            return;
        }
        if !self.may_mention(&main) || told.get(&main).is_some_and(|t| !t.over) {
            return;
        }
        let told_ms = self.clock.now_ms();
        told.insert(
            main,
            Told {
                told_ms,
                over: back,
                reply,
                other_replies: Vec::new(),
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

    fn credentials() -> Arc<CredentialManager> {
        Arc::new(CredentialManager::new("kit", Arc::default()))
    }

    #[test]
    fn a_backup_billed_by_use_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let notice = Notice::new(dir.path(), true, clock, Arc::new(NullSink), credentials());
        let out = [("first/big".into(), ModelError::QuotaExhausted("x".into()))];
        for (backup, billed) in [("minimax/MiniMax-M3", true), ("github-copilot/m", false)] {
            let beside_answer = false;
            let told = notice.standing_in(&StandIn {
                backup,
                out: &out,
                beside_answer,
            });
            assert_eq!(told.unwrap().contains(BILLED_BY_USE), billed, "{backup}");
        }
    }

    /// One turn's answers, each by who wrote its parts and what then reached them, and what is
    /// recorded after it: nothing, or whether the outage is over.
    fn recorded(answers: &[(&[AnsweredBy], &[Reached])]) -> Option<bool> {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let notice = Notice::new(dir.path(), true, clock, Arc::new(NullSink), credentials());
        for (parts, reached) in answers {
            parts
                .iter()
                .for_each(|by| notice.answered("first/big", *by, "second/small"));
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
    fn only_the_matching_unseen_final_reply_can_lose_its_credit() {
        for (pending, delivered) in [(true, false), (true, true), (false, false)] {
            let dir = tempfile::tempdir().unwrap();
            let clock = Arc::new(ManualClock::new(1_800_000_000_000));
            let reply = pending.then(|| "out:fictional:1".into());
            let notice = Notice::new(dir.path(), true, clock, Arc::new(NullSink), credentials())
                .text_delivery(true, reply);
            notice.answered("first/big", AnsweredBy::BackupText, "second/small");
            notice.answer_ended(Reached::Text);
            Notice::not_sent(dir.path(), "out:older:1").unwrap();
            assert!(notice.read().contains_key("first/big"));
            if delivered {
                notice.answered("first/big", AnsweredBy::BackupTool, "second/small");
                notice.answer_ended(Reached::Message);
            }
            Notice::not_sent(dir.path(), "out:fictional:1").unwrap();
            assert_eq!(
                notice.read().contains_key("first/big"),
                !pending || delivered
            );
        }
    }

    #[test]
    fn a_failed_credit_retraction_is_an_error_not_a_success() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join(TOLD_FILE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "not valid json").unwrap();
        assert!(Notice::not_sent(dir.path(), "out:fictional:1").is_err());
    }

    #[test]
    fn overlapping_backup_replies_keep_each_others_delivery_evidence() {
        for confirmed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let clock = Arc::new(ManualClock::new(1_800_000_000_000));
            let make = |key: &str| {
                Notice::new(
                    dir.path(),
                    true,
                    clock.clone(),
                    Arc::new(NullSink),
                    credentials(),
                )
                .text_delivery(true, Some(key.into()))
            };
            let first = make("out:first:1");
            let second = make("out:second:1");
            assert!(first.may_mention("first/big"));
            assert!(second.may_mention("first/big"));
            first.answered("first/big", AnsweredBy::BackupText, "second/small");
            first.answer_ended(Reached::Text);
            second.answered(
                "first/big",
                if confirmed {
                    AnsweredBy::BackupTool
                } else {
                    AnsweredBy::BackupText
                },
                "second/small",
            );
            second.answer_ended(if confirmed {
                Reached::Message
            } else {
                Reached::Text
            });
            Notice::not_sent(dir.path(), "out:first:1").unwrap();
            assert!(first.read().contains_key("first/big"));
            Notice::not_sent(dir.path(), "out:second:1").unwrap();
            assert_eq!(first.read().contains_key("first/big"), confirmed);
        }
    }

    #[test]
    fn durable_delivery_facts_apply_before_credit_and_ignore_main_only_visibility() {
        for (visible, lost) in [(false, false), (false, true), (true, false), (true, true)] {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(ouro_arc::ArcStore::open_bundle(dir.path()).unwrap());
            let clock = Arc::new(ManualClock::new(1_800_000_000_000));
            store
                .set_flag("backup-visible:fictional", true, clock.now_ms())
                .unwrap();
            let notice = Notice::new(
                dir.path(),
                true,
                clock.clone(),
                Arc::new(NullSink),
                credentials(),
            )
            .text_delivery(true, Some("out:fictional:1".into()))
            .with_store(Some(store.clone()));
            notice.standing_in(&StandIn {
                backup: "second/small",
                out: &[(
                    "first/big".into(),
                    ModelError::Unavailable("synthetic".into()),
                )],
                beside_answer: false,
            });
            notice.text_started(0);
            assert!(!store.flag("backup-visible:fictional").unwrap());
            store
                .set_flag("backup-visible:fictional", visible, clock.now_ms())
                .unwrap();
            store
                .set_flag("backup-lost:out:fictional:1", lost, clock.now_ms())
                .unwrap();
            notice.answered("first/big", AnsweredBy::BackupText, "second/small");
            notice.answer_ended(Reached::Text);
            assert_eq!(notice.read().contains_key("first/big"), visible || !lost);
            Notice::not_sent(dir.path(), "out:fictional:1").unwrap();
            assert_eq!(notice.read().contains_key("first/big"), visible);
        }
    }

    #[test]
    fn a_late_visible_receipt_survives_restart_and_stale_loss() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let notice = Notice::new(
            dir.path(),
            true,
            clock.clone(),
            Arc::new(NullSink),
            credentials(),
        )
        .text_delivery(true, Some("out:fictional:1".into()));
        notice.answered("first/big", AnsweredBy::BackupText, "second/small");
        notice.answer_ended(Reached::Text);
        Notice::visible(dir.path(), "fictional").unwrap();
        Notice::not_sent(dir.path(), "out:fictional:1").unwrap();
        let reopened = Notice::new(dir.path(), true, clock, Arc::new(NullSink), credentials());
        assert!(!reopened.may_mention("first/big"));
    }

    #[test]
    fn every_reporting_receipt_contributes_its_own_delivery_evidence() {
        use ouro_core::{ContentBlock, ToolCall};
        use serde_json::json;
        for second in ["delivered", "visible", "ambiguous"] {
            let dir = tempfile::tempdir().unwrap();
            let notice = Notice::new(
                dir.path(),
                true,
                Arc::new(ManualClock::new(1_800_000_000_000)),
                Arc::new(NullSink),
                credentials(),
            )
            .text_delivery(false, None)
            .reporting_to(Some(crate::ReplyTo {
                sense: "teams".into(),
                conversation_id: "family".into(),
                message_id: None,
                in_reply_to: None,
            }));
            notice.answered("first/big", AnsweredBy::BackupTool, "second/small");
            let calls: Vec<_> = ["a", "b"]
                .into_iter()
                .map(|id| ToolCall {
                    id: id.into(),
                    name: "send_message".into(),
                    input: json!({"sense":"teams", "conversation_id":"family", "text":"Report."}),
                })
                .collect();
            let second_receipt = if second == "delivered" {
                json!({"delivered":true})
            } else {
                json!({"handed":true, "turn_key":"b"})
            };
            notice.messages_sent(
                &calls,
                &[
                    ContentBlock::tool_result(
                        "a",
                        json!({"handed":true, "turn_key":"a"}).to_string(),
                        false,
                    ),
                    ContentBlock::tool_result("b", second_receipt.to_string(), false),
                ],
            );
            if second == "visible" {
                Notice::visible(dir.path(), "b").unwrap();
            }
            Notice::not_sent(dir.path(), "out:a:1").unwrap();
            assert!(notice.read().contains_key("first/big"), "{second}");
            Notice::not_sent(dir.path(), "out:b:1").unwrap();
            assert_eq!(
                notice.read().contains_key("first/big"),
                second != "ambiguous"
            );
        }
    }

    #[test]
    fn a_job_counts_only_delivered_words_to_its_own_chat() {
        use ouro_core::{ContentBlock, ToolCall};
        use serde_json::json;
        for (chat, text, receipt, error, counts) in [
            ("family", "Done.", json!({"delivered": true}), false, true),
            (
                " teams:family ",
                "Done.",
                json!({"delivered": true}),
                false,
                true,
            ),
            (
                "unrelated",
                "Done.",
                json!({"delivered": true}),
                false,
                false,
            ),
            ("family", "", json!({"delivered": true}), false, false),
            ("family", "Done.", json!({"handed": true}), false, false),
            ("family", "Done.", json!({"delivered": false}), false, false),
            ("family", "Done.", json!({"delivered": true}), true, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let clock = Arc::new(ManualClock::new(1_800_000_000_000));
            let notice = Notice::new(dir.path(), true, clock, Arc::new(NullSink), credentials())
                .text_delivery(false, None)
                .reporting_to(Some(crate::ReplyTo {
                    sense: "teams".into(),
                    conversation_id: "family".into(),
                    message_id: None,
                    in_reply_to: None,
                }));
            notice.answered("first/big", AnsweredBy::BackupTool, "second/small");
            let call = ToolCall {
                id: "send".into(),
                name: "send_message".into(),
                input: json!({"sense": "teams", "conversation_id": chat, "text": text}),
            };
            let result = ContentBlock::tool_result("send", receipt.to_string(), error);
            notice.messages_sent(&[call], &[result]);
            assert_eq!(notice.read().contains_key("first/big"), counts);
        }
    }

    #[test]
    fn a_word_written_beside_the_answer_leaves_the_mention_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let notice = Notice::new(dir.path(), true, clock, Arc::new(NullSink), credentials());
        let out = [("first/big".into(), ModelError::QuotaExhausted("x".into()))];
        for beside_answer in [true, false] {
            let told = notice.standing_in(&StandIn {
                backup: "second/small",
                out: &out,
                beside_answer,
            });
            let told = told.unwrap();
            assert!(told.contains("second/small is answering"), "{told}");
            assert_eq!(told.contains("you can mention it"), !beside_answer);
        }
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
