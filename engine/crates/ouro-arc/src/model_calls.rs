//! What each model call used, by the job that made it: a habit, a scheduled task, a chat.
//! The daemon writes them and works out what they cost (`ouro-daemon`'s `nerves::costs`).

use crate::error::Result;
use crate::store::ArcStore;
use crate::util::to_i64;
use ouro_core::exec::ReportedUsage;
use rusqlite::params;

/// How long a call is kept: 92 days. Copilot agent, 2027-01-01: this month and the two before it,
/// to compare with; a guess.
const KEPT_MS: u64 = 92 * 24 * 60 * 60 * 1000;

const HOUR_MS: u64 = 60 * 60 * 1000;

/// One call. Tokens and price stay `None` when the provider or the price list doesn't say.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelCallRow {
    pub id: String,
    pub started_ms: u64,
    pub ended_ms: Option<u64>,
    pub job: String,
    pub session: String,
    pub turn_id: Option<String>,
    pub account: Option<String>,
    pub requested_model: Option<String>,
    pub model: String,
    pub actual_model: Option<String>,
    pub response_id: Option<String>,
    pub tokens: Option<ReportedUsage>,
    pub usd: Option<f64>,
}

/// `input` leaves out what was read from and written to the cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CallTokens {
    pub input: u64,
    pub cached: u64,
    pub cache_write: u64,
    pub output: u64,
}

/// What a job's calls on one account and model add up to.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Spent {
    pub job: String,
    pub account: Option<String>,
    pub model: String,
    pub calls: u64,
    /// Calls whose input and output the provider reported, which are all that `tokens` adds up.
    pub counted: u64,
    pub tokens: CallTokens,
    /// Calls with a known price, which are all that `usd` adds up.
    pub priced: u64,
    pub usd: f64,
}

/// What a job used in one hour of the clock, `hour` counted from 1970.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JobHour {
    pub job: String,
    pub hour: u64,
    pub calls: u64,
    pub counted: u64,
    pub tokens: u64,
    pub priced: u64,
    pub usd: f64,
}

impl ArcStore {
    /// Saves `call`, replacing what an earlier look at it said. It is saved as it starts and again
    /// as it ends, so a call the daemon died in still shows.
    pub fn record_model_call(&self, call: &ModelCallRow) -> Result<()> {
        let started = to_i64(call.started_ms, "started_ms")?;
        let ended = call.ended_ms.map(|at| to_i64(at, "ended_ms")).transpose()?;
        let count = |of: fn(&ReportedUsage) -> Option<u64>| {
            let n = call.tokens.as_ref().and_then(of);
            n.map(|n| to_i64(n, "tokens")).transpose()
        };
        self.transaction(|tx| {
            tx.conn()
                .prepare_cached(
                    "INSERT OR REPLACE INTO model_calls (id, started_ms, ended_ms, job, session, \
                     account, model, response_id, input_tokens, cached_tokens, \
                     cache_write_tokens, output_tokens, usd, turn_id, requested_model, actual_model, \
                     total_input_tokens) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                )?
                .execute(params![
                    call.id,
                    started,
                    ended,
                    call.job,
                    call.session,
                    call.account,
                    call.model,
                    call.response_id,
                    count(|t| t.input_tokens)?,
                    count(|t| t.cache_read_tokens)?,
                    count(|t| t.cache_write_tokens)?,
                    count(|t| t.output_tokens)?,
                    call.usd,
                    call.turn_id,
                    call.requested_model,
                    call.actual_model,
                    count(|t| t.total_input_tokens)?,
                ])?;
            // told: the `costs` tool and `arc_query` say how far back calls go.
            tx.conn()
                .prepare_cached("DELETE FROM model_calls WHERE started_ms < ?1")?
                .execute([to_i64(
                    call.started_ms.saturating_sub(KEPT_MS),
                    "started_ms",
                )?])?;
            Ok(())
        })
    }

    /// One canonical activity fact per turn, also for wakes without model calls.
    /// A later rest, retry or approval cannot undo a successful side effect.
    pub fn note_turn_activity(&self, turn_id: &str, acted: bool) -> Result<()> {
        self.transaction(|tx| {
            tx.conn().execute(
                "UPDATE turn_attempts SET outcome = CASE \
                 WHEN outcome = 'acted' OR ?2 THEN 'acted' \
                 WHEN activity_tracked THEN 'rested' ELSE outcome END \
                 WHERE inbound_key = ?1",
                params![turn_id, acted],
            )?;
            Ok(())
        })
    }

    /// What calls since `since_ms` add up to, for each job, account and model.
    pub fn spent_since(&self, since_ms: u64) -> Result<Vec<Spent>> {
        self.spent(since_ms, None)
    }

    /// [`Self::spent_since`] for the calls of `session` and its sub-agents alone.
    pub fn spent_by_session_since(&self, session: &str, since_ms: u64) -> Result<Vec<Spent>> {
        self.spent(since_ms, Some(session))
    }

    fn spent(&self, since_ms: u64, session: Option<&str>) -> Result<Vec<Spent>> {
        self.read_transaction(|tx| {
            let mut rows = tx.conn().prepare_cached(
                "WITH calls AS (SELECT *, fresh IS NOT NULL AND output_tokens IS NOT NULL AS counted \
                 FROM (SELECT *, coalesce(input_tokens, max(0, total_input_tokens \
                 - coalesce(cached_tokens, 0) - coalesce(cache_write_tokens, 0))) AS fresh \
                 FROM model_calls) WHERE started_ms >= ?1 AND (?2 IS NULL OR session = ?2 \
                 OR substr(session, 1, length(?2) + 5) = ?2 || '/sub-')) \
                 SELECT job, account, coalesce(actual_model, model), count(*), sum(counted), \
                 coalesce(sum(CASE WHEN counted THEN fresh END), 0), \
                 coalesce(sum(CASE WHEN counted THEN cached_tokens END), 0), \
                 coalesce(sum(CASE WHEN counted THEN cache_write_tokens END), 0), \
                 coalesce(sum(CASE WHEN counted THEN output_tokens END), 0), \
                 count(usd), total(usd) \
                 FROM calls GROUP BY 1, 2, 3",
            )?;
            let rows = rows.query_map(params![to_i64(since_ms, "since_ms")?, session], |r| {
                Ok(Spent {
                    job: r.get(0)?,
                    account: r.get(1)?,
                    model: r.get(2)?,
                    calls: r.get(3)?,
                    counted: r.get(4)?,
                    tokens: CallTokens {
                        input: r.get(5)?,
                        cached: r.get(6)?,
                        cache_write: r.get(7)?,
                        output: r.get(8)?,
                    },
                    priced: r.get(9)?,
                    usd: r.get(10)?,
                })
            })?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
    }

    /// What each job used in each hour since `since_ms`, for the hours it made calls in.
    pub fn job_hours_since(&self, since_ms: u64) -> Result<Vec<JobHour>> {
        self.read_transaction(|tx| {
            let mut rows = tx.conn().prepare_cached(
                "WITH calls AS (SELECT *, fresh IS NOT NULL AND output_tokens IS NOT NULL AS counted \
                 FROM (SELECT *, coalesce(input_tokens, max(0, total_input_tokens \
                 - coalesce(cached_tokens, 0) - coalesce(cache_write_tokens, 0))) AS fresh \
                 FROM model_calls) WHERE started_ms >= ?1) \
                 SELECT job, started_ms / ?2, count(*), sum(counted), \
                 coalesce(sum(CASE WHEN counted THEN \
                 fresh + coalesce(cached_tokens, 0) + coalesce(cache_write_tokens, 0) + output_tokens END), 0), \
                 count(usd), total(usd) \
                 FROM calls GROUP BY 1, 2 ORDER BY 1, 2",
            )?;
            let bound = [to_i64(since_ms, "since_ms")?, to_i64(HOUR_MS, "hour")?];
            let rows = rows.query_map(bound, |r| {
                Ok(JobHour {
                    job: r.get(0)?,
                    hour: r.get(1)?,
                    calls: r.get(2)?,
                    counted: r.get(3)?,
                    tokens: r.get(4)?,
                    priced: r.get(5)?,
                    usd: r.get(6)?,
                })
            })?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
    }
}
