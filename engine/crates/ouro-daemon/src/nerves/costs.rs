//! What the agent's work costs: every model call with the job that made it, what they add up to,
//! and a line for the agent when a job suddenly costs far more than it usually does. Nothing here
//! stops or slows a call.

use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use ouro_arc::{
    ArcStore, CallTokens, JobHour, ModelCallRow, NoticeDecision, NoticePolicy, Spent,
    format_iso8601_utc,
};
use ouro_core::exec::{ModelCall, ModelCallLog};
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::{CancelToken, Clock, ContentBlock, Message, Role};
use ouro_mind::now::NEWS_PREFIX;
use ouro_providers::prices::{PRICES_READ_ON, list_price};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

const HOUR_MS: u64 = 60 * 60 * 1000;
const DAY_HOURS: u64 = 24;

/// How many times its usual hour a job's hour has to cost to be told. Copilot agent, 2027-01-01,
/// for #4129: a job at 20 times its usual cost passes 10 times within the hour even when it starts
/// halfway through one. A guess: no real spending was measured.
const JUMP: f64 = 10.0;

/// How many days before the last one a job's usual hour comes from. Copilot agent, 2027-01-01: a
/// weekly habit runs five times in them; a guess.
const USUAL_DAYS: u64 = 35;

/// How many hours, or other jobs, it takes to know what is usual. Copilot agent, 2027-01-01: the
/// fewest whose middle one isn't moved by one odd one. A habit or scheduled task does the same
/// work each time, so one hour of its own is enough.
const ENOUGH: usize = 3;

/// How long a turn runs before it is told what it has used. Copilot agent, 2027-01-02, for #6520:
/// on the day a person found the charges first, nine turns ran longer than this. A guess.
const LONG_TURN_MS: u64 = HOUR_MS / 2;

/// The job of model calls that no one session makes: reading memories, and MCP servers that think
/// with the agent's model.
pub(crate) const BACKGROUND: &str = "background";
pub(crate) const WEB_SEARCH: &str = "web_search";
pub(crate) const DAILY_READ: &str = "daily_read";

const SCHEDULED: &str = "scheduled:";

/// The job `session` works for: a sub-agent's calls are its parent's, and those of a reminder
/// about a handed-off job are that job's.
fn job_of(session: &str) -> String {
    let job = session.split("/sub-").next().unwrap_or(session);
    let task = job.strip_prefix(SCHEDULED);
    match task.and_then(crate::heart::hand_off::job_of_wake) {
        Some((_, of)) => format!("{SCHEDULED}{of}"),
        None => job.to_owned(),
    }
}

/// Saves the model calls of one session, or of one turn of it.
struct Ledger {
    store: Arc<ArcStore>,
    clock: Arc<dyn Clock>,
    sink: Arc<dyn TelemetrySink>,
    session: String,
    turn: Option<String>,
}

impl ModelCallLog for Ledger {
    fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    fn record(&self, call: ModelCall, ended_ms: Option<u64>) {
        let model = call.actual_model.unwrap_or(call.model);
        let usd = (call.usage.as_ref())
            .zip(call.account.as_deref())
            .and_then(|(usage, account)| list_price(account, &model, usage));
        let row = ModelCallRow {
            id: call.id,
            started_ms: call.started_ms,
            ended_ms,
            job: job_of(&self.session),
            session: self.session.clone(),
            turn: self.turn.clone(),
            account: call.account,
            model,
            response_id: call.response_id,
            tokens: call.usage.map(|u| CallTokens {
                input: u.input_tokens,
                cached: u.cache_read_tokens,
                cache_write: u.cache_write_tokens,
                output: u.output_tokens,
            }),
            usd,
        };
        if let Err(error) = self.store.record_model_call(&row) {
            self.sink.emit(
                TelemetryEvent::new("daemon", "model_call_unsaved", Level::Warn, self.now_ms())
                    .attr("error", error.to_string()),
            );
        }
    }

    fn acted(&self) {}
}

pub(crate) fn ledger(
    store: &Arc<ArcStore>,
    clock: &Arc<dyn Clock>,
    sink: Arc<dyn TelemetrySink>,
    session: &str,
    turn: Option<&str>,
) -> Arc<dyn ModelCallLog> {
    Arc::new(Ledger {
        store: Arc::clone(store),
        clock: Arc::clone(clock),
        sink,
        session: session.to_owned(),
        turn: turn.map(str::to_owned),
    })
}

/// `cancel`, whose model calls `ledger` saves when there is one.
pub(crate) fn counted(cancel: &CancelToken, ledger: Option<&Arc<dyn ModelCallLog>>) -> CancelToken {
    let cancel = cancel.clone();
    match ledger {
        Some(ledger) => cancel.with_model_calls(Arc::clone(ledger)),
        None => cancel,
    }
}

/// What an hour is measured in.
#[derive(Clone, Copy)]
enum By {
    Usd,
    Tokens,
    Calls,
}

impl By {
    /// What `hour` came to, `None` when it can't be told this way. Calls without tokens were mostly
    /// refused or are still running, so they say nothing about an hour that has others.
    fn of(self, hour: &JobHour) -> Option<f64> {
        match self {
            Self::Usd => (hour.priced > 0 && hour.priced == hour.counted).then_some(hour.usd),
            Self::Tokens => (hour.counted > 0).then_some(hour.tokens as f64),
            Self::Calls => (hour.counted == 0).then_some(hour.calls as f64),
        }
    }

    /// The middle of `hours`, when there are `enough`.
    fn middle(self, hours: &[&JobHour], enough: usize) -> Option<f64> {
        // Some of these have tokens, so hours without any were hours of refusals.
        if matches!(self, Self::Calls) && hours.iter().any(|h| h.counted > 0) {
            return None;
        }
        middle(hours.iter().filter_map(|h| self.of(h)).collect(), enough)
    }
}

fn middle(mut of: Vec<f64>, enough: usize) -> Option<f64> {
    of.sort_by(f64::total_cmp);
    of.get(of.len() / 2).copied().filter(|_| of.len() >= enough)
}

/// The kind of a job that does the same work each time. A chat isn't one.
fn repeats(job: &str) -> Option<&'static str> {
    ["habit:", SCHEDULED]
        .into_iter()
        .find(|kind| job.starts_with(kind))
}

/// An hour in which a job cost far more than it usually does.
#[derive(Debug, PartialEq)]
struct Jump<'a> {
    hour: &'a JobHour,
    times: f64,
    /// Whether it is held against other jobs of its kind, for want of hours of its own.
    others: bool,
}

/// `hour` as a jump, when it is one against each job's hours `before`.
fn jump<'a>(hour: &'a JobHour, before: &BTreeMap<&str, Vec<&JobHour>>) -> Option<Jump<'a>> {
    let kind = repeats(&hour.job);
    let own = before.get(hour.job.as_str());
    let (times, others) = [By::Usd, By::Tokens, By::Calls]
        .into_iter()
        .find_map(|by| {
            let now = by.of(hour)?;
            let (usual, others) = match (own, kind) {
                (Some(own), _) => (
                    by.middle(own, if kind.is_some() { 1 } else { ENOUGH })?,
                    false,
                ),
                (None, Some(kind)) => {
                    let alike = before.iter().filter(|(job, _)| job.starts_with(kind));
                    let each = alike.filter_map(|(_, hours)| by.middle(hours, 1)).collect();
                    (middle(each, ENOUGH)?, true)
                }
                (None, None) => return None,
            };
            (usual > 0.0).then(|| (now / usual, others))
        })?;
    (times >= JUMP).then_some(Jump {
        hour,
        times,
        others,
    })
}

/// Each job's newest jump in the day up to `now_hour`. `hours` are in order for each job.
fn jumps(hours: &[JobHour], now_hour: u64) -> Vec<Jump<'_>> {
    let recent = |h: &&JobHour| h.hour + DAY_HOURS > now_hour;
    let mut before: BTreeMap<&str, Vec<&JobHour>> = BTreeMap::new();
    for hour in hours.iter().filter(|h| !recent(h)) {
        before.entry(&hour.job).or_default().push(hour);
    }
    let found = hours.iter().filter(recent).filter_map(|h| jump(h, &before));
    let newest: BTreeMap<&str, Jump<'_>> = found.map(|j| (j.hour.job.as_str(), j)).collect();
    newest.into_values().collect()
}

fn in_short(tokens: u64) -> String {
    match tokens {
        0..1_000 => tokens.to_string(),
        1_000..1_000_000 => format!("{:.0}K", tokens as f64 / 1e3),
        _ => format!("{:.1}M", tokens as f64 / 1e6),
    }
}

/// What `calls` used, when `counted` of them have tokens and `priced` a price.
fn used(calls: u64, (counted, tokens): (u64, u64), (priced, usd): (u64, f64)) -> String {
    let tokens = match counted {
        0 => "tokens unknown".into(),
        n if n < calls => format!("at least {} tokens", in_short(tokens)),
        _ => format!("{} tokens", in_short(tokens)),
    };
    let money = match priced {
        0 => "price unknown".into(),
        n if n < calls => format!("at least ${usd:.2} at list prices"),
        _ => format!("${usd:.2} at list prices"),
    };
    format!("{tokens}, {money}")
}

fn model_calls(calls: u64) -> String {
    format!(
        "{calls} model {}",
        if calls == 1 { "call" } else { "calls" }
    )
}

impl Jump<'_> {
    /// What `who` did.
    fn what(&self, who: &str) -> String {
        let hour = self.hour;
        let usual = if self.others {
            "what others like it usually cost in an hour (it has no history of its own)"
        } else {
            "its usual hour"
        };
        format!(
            "cost jump: {who} made {} in the hour from {} ({}), about {:.0} times {usual}. \
             Nothing was stopped.",
            model_calls(hour.calls),
            format_iso8601_utc(hour.hour * HOUR_MS),
            used(
                hour.calls,
                (hour.counted, hour.tokens),
                (hour.priced, hour.usd)
            ),
            self.times
        )
    }

    fn line(&self) -> String {
        format!(
            "{} Look at why, and tell whoever it matters to. `costs` has the totals.",
            self.what(&format!("`{}`", self.hour.job))
        )
    }
}

/// What `session` should hear of jobs whose cost jumped in the last day. It hears of each job
/// once a day, and every session hears it, so a habit that runs all night doesn't keep it to itself.
pub(crate) fn jumps_untold(arc: &ArcStore, session: &str, now_ms: u64) -> Option<String> {
    let hours = hours_to_compare(arc, now_ms)?;
    let lines: Vec<String> = jumps(&hours, now_ms / HOUR_MS)
        .iter()
        .filter(|jump| is_news(arc, session, &jump.hour.job, now_ms))
        .map(Jump::line)
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn hours_to_compare(arc: &ArcStore, now_ms: u64) -> Option<Vec<JobHour>> {
    let back = (USUAL_DAYS + 1) * DAY_HOURS * HOUR_MS;
    arc.job_hours_since(now_ms.saturating_sub(back)).ok()
}

/// Whether `session` hasn't heard of `job`'s jump in the last day. It counts as told from here on.
fn is_news(arc: &ArcStore, session: &str, job: &str, now_ms: u64) -> bool {
    let day_ms = DAY_HOURS * HOUR_MS;
    let once_a_day = NoticePolicy {
        dedup_window_ms: day_ms,
        rate_window_ms: day_ms,
        rate_limit: u32::MAX,
    };
    let told = arc.admit_notice(&format!("cost-jump:{session}"), job, now_ms, &once_a_day);
    matches!(told, Ok(NoticeDecision::Send))
}

/// What a running turn hears of its own cost between its model calls: that its job's cost jumped,
/// or, when it runs long without that, what it has used. A turn of any trust hears it, so it names
/// no session.
pub(crate) struct OwnCost<'a> {
    arc: &'a ArcStore,
    clock: &'a dyn Clock,
    session: &'a str,
    for_owner: bool,
    turn: Option<&'a str>,
    began_ms: u64,
    /// Whether the turn's job has jumped, told now or earlier that day.
    jumped: bool,
    told: bool,
}

impl<'a> OwnCost<'a> {
    /// `for_owner`: only the owner's own read what this turn answers, so it may speak of the cost.
    pub(crate) fn of_turn(
        arc: &'a ArcStore,
        clock: &'a dyn Clock,
        session: &'a str,
        for_owner: bool,
    ) -> Self {
        Self {
            arc,
            clock,
            session,
            for_owner,
            turn: None,
            began_ms: clock.now_ms(),
            jumped: false,
            told: false,
        }
    }

    /// It is turn `key`, which may have begun in a daemon before this one: it has run since its
    /// first model call, however often it was restarted.
    pub(crate) fn keyed(mut self, key: &'a str) -> Self {
        self.turn = Some(key);
        if let Ok(Some(first_ms)) = self.arc.first_model_call(key) {
            self.began_ms = self.began_ms.min(first_ms);
        }
        self
    }

    /// To call before each model call, with the history it goes on from.
    pub(crate) fn news(&mut self, history: &[Message]) -> Option<String> {
        let now_ms = self.clock.now_ms();
        self.told |= self.turn.is_some_and(|key| heard(history, key));
        let what = self.jump(now_ms).or_else(|| self.so_far(now_ms))?;
        self.told = true;
        let whom = if self.for_owner {
            "If it matters to your owner, say so. `costs` has the totals."
        } else {
            "This is for you, not for the chat."
        };
        Some(format!(
            "{NEWS_PREFIX} {what} Weigh what is left against what was asked: finish, find a \
             cheaper way, or go on. {whom}"
        ))
    }

    fn jump(&mut self, now_ms: u64) -> Option<String> {
        if self.jumped || self.used()?.calls == 0 {
            return None;
        }
        let job = job_of(self.session);
        let hours = hours_to_compare(self.arc, now_ms)?;
        let found = jumps(&hours, now_ms / HOUR_MS);
        let jump = (found.iter())
            .find(|jump| jump.hour.job == job && jump.hour.hour >= self.began_ms / HOUR_MS)?;
        self.jumped = true;
        is_news(self.arc, self.session, &job, now_ms).then(|| jump.what("the job of this turn"))
    }

    fn so_far(&self, now_ms: u64) -> Option<String> {
        let ran_ms = now_ms.saturating_sub(self.began_ms);
        if self.told || ran_ms < LONG_TURN_MS {
            return None;
        }
        let spent = self.used().filter(|spent| spent.calls > 0)?;
        let t = spent.tokens;
        Some(format!(
            "cost so far: this turn made {} in the last {} minutes, its sub-agents' included \
             ({}). Nothing was stopped.",
            model_calls(spent.calls),
            ran_ms / 60_000,
            used(
                spent.calls,
                (spent.counted, t.input + t.cached + t.cache_write + t.output),
                (spent.priced, spent.usd)
            )
        ))
    }

    fn used(&self) -> Option<Spent> {
        let spent = self
            .arc
            .spent_by_session_since(self.session, self.turn, self.began_ms);
        let mut total = Spent::default();
        spent.ok()?.iter().for_each(|one| add(&mut total, one));
        Some(total)
    }
}

/// Whether turn `key` was told of its cost, in this attempt or an earlier one. Its saved history
/// says so, which has the line exactly when the agent does.
fn heard(history: &[Message], key: &str) -> bool {
    let line = format!("{NEWS_PREFIX} cost");
    crate::resume::own(history, key)
        .filter(|message| message.role == Role::User)
        .flat_map(|message| &message.content)
        .any(|block| matches!(block, ContentBlock::Text { text, .. } if text.starts_with(&line)))
}

fn add(to: &mut Spent, one: &Spent) {
    to.calls += one.calls;
    to.counted += one.counted;
    to.priced += one.priced;
    to.usd += one.usd;
    to.tokens.input += one.tokens.input;
    to.tokens.cached += one.tokens.cached;
    to.tokens.cache_write += one.tokens.cache_write;
    to.tokens.output += one.tokens.output;
}

fn as_json(spent: &Spent) -> Value {
    let t = spent.tokens;
    let mut out = json!({"calls": spent.calls});
    out["tokens"] = if spent.counted == 0 && spent.calls > 0 {
        "unknown".into()
    } else {
        json!({"input": t.input, "cached": t.cached, "cache_write": t.cache_write, "output": t.output})
    };
    out["usd"] = if spent.priced == 0 && spent.calls > 0 {
        "unknown".into()
    } else {
        json!((spent.usd * 1e4).round() / 1e4)
    };
    for (key, known) in [
        ("calls_with_unknown_tokens", spent.counted),
        ("calls_with_unknown_price", spent.priced),
    ] {
        if known < spent.calls {
            out[key] = (spent.calls - known).into();
        }
    }
    out
}

/// `spent` added up by what `name` says of each, the dearest first.
fn by(spent: &[Spent], key: &str, name: impl Fn(&Spent) -> &str) -> Vec<Value> {
    let mut sums: BTreeMap<&str, Spent> = BTreeMap::new();
    for one in spent {
        add(sums.entry(name(one)).or_default(), one);
    }
    let mut sums: Vec<_> = sums.into_iter().collect();
    sums.sort_by(|(_, a), (_, b)| b.usd.total_cmp(&a.usd).then(b.calls.cmp(&a.calls)));
    sums.iter()
        .map(|(name, sum)| {
            let mut row = as_json(sum);
            row[key] = (*name).into();
            row
        })
        .collect()
}

/// When today and this month began in `zone`.
fn began(now_ms: u64, zone: &TimeZone) -> Option<[u64; 2]> {
    let now = Timestamp::from_millisecond(i64::try_from(now_ms).ok()?).ok()?;
    let day = now.to_zoned_datetime(zone.clone()).start_of_day().ok()?;
    let month = day
        .checked_sub((i64::from(day.day()) - 1).days())
        .ok()?
        .start_of_day()
        .ok()?;
    [day, month]
        .map(|at| u64::try_from(at.timestamp().as_millisecond()).ok())
        .into_iter()
        .collect::<Option<Vec<_>>>()?
        .try_into()
        .ok()
}

/// What `costs` answers: today's and this month's calls by job, account and model.
pub(crate) fn report(arc: &ArcStore, now_ms: u64, zone: &TimeZone) -> Result<Value, String> {
    let [day, month] = began(now_ms, zone).ok_or("can't tell when today began")?;
    let mut out = json!({
        "prices": format!(
            "What each provider asks in US dollars, read on {PRICES_READ_ON}. A plan you already \
             pay for can make a call cost less. `unknown` isn't zero."
        ),
        "counts": "Model calls made on this machine, chats, habits, tasks and their sub-agents, \
                   since this version started counting them.",
    });
    for (name, since) in [("today", day), ("this_month", month)] {
        let spent = arc.spent_since(since).map_err(|e| e.to_string())?;
        let mut total = Spent::default();
        spent.iter().for_each(|one| add(&mut total, one));
        let mut period = as_json(&total);
        period["since"] = format_iso8601_utc(since).into();
        period["by_job"] = by(&spent, "job", |s| &s.job).into();
        period["by_account"] = by(&spent, "account", |s| {
            s.account.as_deref().unwrap_or("unknown")
        })
        .into();
        period["by_model"] = by(&spent, "model", |s| &s.model).into();
        out[name] = period;
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn hour(job: &str, hour: u64, calls: u64, usd: Option<f64>) -> JobHour {
        JobHour {
            job: job.into(),
            hour,
            calls,
            counted: calls,
            tokens: calls * 1_000,
            priced: usd.map_or(0, |_| calls),
            usd: usd.unwrap_or_default(),
        }
    }

    fn told(hours: &[JobHour], now_hour: u64) -> Vec<(&str, f64, bool)> {
        let told = jumps(hours, now_hour).into_iter();
        told.map(|j| (j.hour.job.as_str(), j.times, j.others))
            .collect()
    }

    #[test]
    fn a_job_is_held_against_its_own_hours_or_its_kind_when_it_is_new() {
        // A cheap one every hour, and a weekly one.
        let mut hours: Vec<JobHour> = (0..168)
            .map(|n| hour("habit:pulse", n, 1, Some(0.01)))
            .collect();
        hours.push(hour("habit:weekly", 1, 1, Some(0.05)));
        hours.push(hour("habit:weekly", 200, 20, Some(1.0)));
        // A chat is never like another, so a new one isn't told.
        hours.push(hour("cli", 200, 9, Some(5.0)));
        assert_eq!(told(&hours, 200), [("habit:weekly", 20.0, false)]);
        hours.push(hour("habit:new", 200, 40, Some(1.0)));
        assert_eq!(told(&hours, 200).len(), 1, "two others are too few");
        hours.push(hour("habit:third", 2, 1, Some(0.05)));
        assert!(told(&hours, 200).contains(&("habit:new", 20.0, true)));
        // A day later it is old news.
        assert_eq!(told(&hours, 224), []);
    }

    #[test]
    fn calls_that_came_back_with_nothing_neither_hide_a_jump_nor_make_one() {
        let failed = |mut one: JobHour, failed: u64| {
            one.calls += failed;
            one
        };
        let usual = || (0..4).map(|n| failed(hour("habit:tidy", n * 24, 2, Some(0.01)), n % 2));
        let with = |now: JobHour| usual().chain([now]).collect::<Vec<_>>();
        let dearer = with(failed(hour("habit:tidy", 200, 2, Some(0.50)), 1));
        assert_eq!(told(&dearer, 200), [("habit:tidy", 50.0, false)]);
        let refused = with(failed(hour("habit:tidy", 200, 1, Some(0.01)), 40));
        assert_eq!(told(&refused, 200), []);
        let down = with(failed(hour("habit:tidy", 200, 0, None), 40));
        assert_eq!(told(&down, 200), []);
        // Without a price, tokens tell, and calls do for a provider that reports neither.
        let unpriced = with(hour("habit:tidy", 200, 20, None));
        assert_eq!(told(&unpriced, 200), [("habit:tidy", 10.0, false)]);
        let silent = |at, calls| failed(hour("habit:tidy", at, 0, None), calls);
        let hours = [silent(0, 2), silent(24, 2), silent(200, 40)];
        assert_eq!(told(&hours, 200), [("habit:tidy", 20.0, false)]);
    }

    #[test]
    fn a_job_is_whoever_started_the_work() {
        for (session, job) in [
            ("habit:tidy/sub-1/sub-2", "habit:tidy"),
            ("scheduled:wake-job-7-3", "scheduled:job-7"),
            ("scheduled:job-7/sub-1", "scheduled:job-7"),
            ("chat:sam", "chat:sam"),
        ] {
            assert_eq!(job_of(session), job);
        }
    }

    #[test]
    fn a_dearer_model_is_a_jump_even_when_the_calls_are_the_same() {
        let mut hours: Vec<JobHour> = (0..4).map(|n| hour("cli", n, 5, Some(0.01))).collect();
        hours.push(hour("cli", 100, 5, Some(0.50)));
        let told = jumps(&hours, 100);
        assert_eq!(told[0].times, 50.0);
        assert!(
            told[0].line().contains("$0.50 at list prices"),
            "{}",
            told[0].line()
        );
    }

    #[test]
    fn a_day_and_a_month_begin_where_the_agent_lives() {
        let zone = TimeZone::get("America/Los_Angeles").unwrap();
        // 2027-02-01 05:00 UTC is still the last evening of January there.
        let now: Timestamp = "2027-02-01T05:00:00Z".parse().unwrap();
        let began = began(u64::try_from(now.as_millisecond()).unwrap(), &zone).unwrap();
        assert_eq!(
            began.map(format_iso8601_utc),
            ["2027-01-31T08:00:00Z", "2027-01-01T08:00:00Z"]
        );
    }
}
