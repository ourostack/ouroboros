//! What the owner said yes to, kept under his reason for it. Only his own chat and the turn that
//! settles the next ask are shown it, as it can name what another person asked for. It stays on this
//! machine: on another, a yes that isn't there only means he's asked.

use crate::store::Tx;
use crate::util::sha256_hex;
use crate::{ArcStore, Result};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Yeses to one reason before it may be gone by without asking. The author of the plan for #6565
/// guessed 3 on 2027-01-01; nobody measured it.
pub const YESES_TO_GO_AHEAD: usize = 3;

/// What one of the two counted stretches covers. Chosen 2027-01-02 for #6565, not measured.
const COUNTED_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// A yes, as the owner gave it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Yes {
    /// His own words.
    pub words: String,
    /// What it was for: the question he answered.
    pub thing: String,
    /// Who it was for, by name.
    pub who_for: Vec<String>,
    /// The chat it was for, as `sense:chat`.
    pub chat: Option<String>,
    pub at_ms: u64,
}

/// A time the agent went by a reason without asking.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WentAhead {
    pub thing: String,
    pub who_for: Vec<String>,
    pub at_ms: u64,
}

/// A reason, with each yes given for it, oldest first.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Agreed {
    #[serde(skip)]
    pub id: String,
    /// `None` until he says why: such a yes speaks for nothing else.
    pub reason: Option<String>,
    pub yeses: Vec<Yes>,
    #[serde(default)]
    pub went_ahead: Vec<WentAhead>,
    /// When he last put the agent right about this reason.
    #[serde(default)]
    pub put_right_at_ms: Option<u64>,
}

impl Agreed {
    /// How often he agreed since he last put the agent right.
    pub fn times(&self) -> usize {
        let since = self.put_right_at_ms.unwrap_or(0);
        self.yeses.iter().filter(|y| y.at_ms > since).count()
    }

    /// Whether he agreed with the reason often enough to go by it without asking, where it holds.
    pub fn may_go_ahead(&self) -> bool {
        self.reason.is_some() && self.times() >= YESES_TO_GO_AHEAD
    }

    fn last_ms(&self) -> u64 {
        self.yeses.iter().map(|y| y.at_ms).max().unwrap_or(0)
    }
}

/// What happened on one stretch of days.
#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct Counts {
    pub asked: usize,
    pub went_ahead: usize,
    pub put_right: usize,
}

/// Only times, so a yes that was taken back leaves nothing of itself here.
#[derive(Default, Serialize, Deserialize)]
struct Times(BTreeMap<String, Vec<u64>>);

const TIMES: &str = "agreed_times";

fn body(tx: &Tx<'_>, key: &str) -> Result<Option<String>> {
    Ok(tx
        .conn()
        .query_row(
            "SELECT body FROM runtime_blobs WHERE key = ?1",
            [key],
            |r| r.get(0),
        )
        .optional()?)
}

fn put(tx: &Tx<'_>, key: &str, body: &str) -> Result<()> {
    tx.conn().execute(
        "INSERT INTO runtime_blobs (key, body) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET body = excluded.body, generation = generation + 1",
        params![key, body],
    )?;
    Ok(())
}

fn read(tx: &Tx<'_>, id: &str) -> Result<Option<Agreed>> {
    let Some(body) = body(tx, &format!("agreed:{id}"))? else {
        return Ok(None);
    };
    let mut agreed: Agreed = serde_json::from_str(&body)?;
    agreed.id = id.into();
    Ok(Some(agreed))
}

/// Saves a reason, or forgets it once no yes is left for it.
fn save(tx: &Tx<'_>, agreed: &Agreed) -> Result<()> {
    let key = format!("agreed:{}", agreed.id);
    if agreed.yeses.is_empty() {
        tx.conn()
            .execute("DELETE FROM runtime_blobs WHERE key = ?1", [key])?;
        return Ok(());
    }
    put(tx, &key, &serde_json::to_string(agreed)?)
}

/// Notes that `what` happened, for the counts he can ask for.
pub(crate) fn count(tx: &Tx<'_>, what: &str, at_ms: u64) -> Result<()> {
    let mut times: Times = match body(tx, TIMES)? {
        Some(body) => serde_json::from_str(&body)?,
        None => Times::default(),
    };
    for all in times.0.values_mut() {
        all.retain(|t| t.saturating_add(2 * COUNTED_MS) >= at_ms);
    }
    times.0.entry(what.into()).or_default().push(at_ms);
    put(tx, TIMES, &serde_json::to_string(&times)?)
}

/// The same reason in the same words is one reason.
fn id_of(reason: &str) -> String {
    let same = reason.trim().trim_end_matches('.').to_lowercase();
    sha256_hex(same.as_bytes())[..10].into()
}

impl ArcStore {
    /// Every reason he agreed with, and each yes that has none yet, the latest first.
    pub fn agreed(&self) -> Result<Vec<Agreed>> {
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT substr(key, length('agreed:') + 1), body FROM runtime_blobs
                 WHERE key GLOB 'agreed:*'",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let mut all = Vec::new();
            for (id, body) in rows.collect::<rusqlite::Result<Vec<(String, String)>>>()? {
                let mut agreed: Agreed = serde_json::from_str(&body)?;
                agreed.id = id;
                all.push(agreed);
            }
            all.sort_by(|a, b| (b.last_ms(), &a.id).cmp(&(a.last_ms(), &b.id)));
            Ok(all)
        })
    }

    /// Keeps a yes under `reason`, or under the kept reason `goes_by` when he gave no other.
    /// Without either it is kept by itself until he says why.
    pub fn keep_yes(
        &self,
        mut yes: Yes,
        reason: Option<&str>,
        goes_by: Option<&str>,
    ) -> Result<Agreed> {
        self.transaction(|tx| {
            let known = match (reason, goes_by) {
                (None, Some(id)) => read(tx, id)?,
                (Some(reason), _) => read(tx, &id_of(reason))?,
                (None, None) => None,
            };
            let mut agreed = known.unwrap_or_else(|| Agreed {
                id: reason.map_or_else(
                    || id_of(&format!("{}\n{}\n{}", yes.at_ms, yes.thing, yes.words)),
                    id_of,
                ),
                reason: reason.map(str::to_string),
                ..Agreed::default()
            });
            // Its time is how one yes is told from another.
            while agreed.yeses.iter().any(|y| y.at_ms == yes.at_ms) {
                yes.at_ms += 1;
            }
            agreed.yeses.push(yes);
            save(tx, &agreed)?;
            Ok(agreed)
        })
    }

    /// Puts the yeses kept as `id` under `reason`, with any already there. `None` when there is no
    /// such id.
    pub fn give_reason(&self, id: &str, reason: &str) -> Result<Option<Agreed>> {
        self.transaction(|tx| {
            let Some(old) = read(tx, id)? else {
                return Ok(None);
            };
            let to = id_of(reason);
            let mut agreed = match read(tx, &to)? {
                Some(known) if to != id => {
                    let mut known = known;
                    known.yeses.extend(old.yeses);
                    known.yeses.sort_by_key(|y| y.at_ms);
                    known.went_ahead.extend(old.went_ahead);
                    known.put_right_at_ms = known.put_right_at_ms.max(old.put_right_at_ms);
                    known
                }
                _ => old,
            };
            agreed.id = to;
            agreed.reason = Some(reason.into());
            tx.conn().execute(
                "DELETE FROM runtime_blobs WHERE key = 'agreed:' || ?1",
                [id],
            )?;
            save(tx, &agreed)?;
            Ok(Some(agreed))
        })
    }

    /// Forgets the yes given at `at_ms` for reason `id`, or all of them. `false` when there is none.
    pub fn take_back_yes(&self, id: &str, at_ms: Option<u64>) -> Result<bool> {
        self.transaction(|tx| {
            let Some(mut agreed) = read(tx, id)? else {
                return Ok(false);
            };
            let had = agreed.yeses.len();
            agreed
                .yeses
                .retain(|y| at_ms.is_some_and(|at| y.at_ms != at));
            save(tx, &agreed)?;
            Ok(agreed.yeses.len() < had)
        })
    }

    /// He put the agent right about reason `id`, so it is asked about again. `false` when there is
    /// no such reason.
    pub fn put_right(&self, id: &str, at_ms: u64) -> Result<bool> {
        self.transaction(|tx| {
            let Some(mut agreed) = read(tx, id)? else {
                return Ok(false);
            };
            agreed.put_right_at_ms = Some(at_ms);
            save(tx, &agreed)?;
            count(tx, "put_right", at_ms)?;
            Ok(true)
        })
    }

    /// The agent went by reason `id` without asking. `None` when there is no such reason.
    pub fn went_ahead(&self, id: &str, what: WentAhead) -> Result<Option<Agreed>> {
        self.transaction(|tx| {
            let Some(mut agreed) = read(tx, id)? else {
                return Ok(None);
            };
            count(tx, "went_ahead", what.at_ms)?;
            (agreed.went_ahead).retain(|w| w.at_ms.saturating_add(COUNTED_MS) >= what.at_ms);
            agreed.went_ahead.push(what);
            save(tx, &agreed)?;
            Ok(Some(agreed))
        })
    }

    /// The last 30 days, and the 30 before.
    pub fn agreed_counts(&self, now_ms: u64) -> Result<(Counts, Counts)> {
        let body = self.read_transaction(|tx| body(tx, TIMES))?;
        let times: Times = match body {
            Some(body) => serde_json::from_str(&body)?,
            None => Times::default(),
        };
        let counts = |from: u64, to: u64| {
            let of = |what: &str| {
                let all = times.0.get(what).map_or(&[][..], Vec::as_slice);
                all.iter().filter(|t| **t > from && **t <= to).count()
            };
            Counts {
                asked: of("asked"),
                went_ahead: of("went_ahead"),
                put_right: of("put_right"),
            }
        };
        let month = now_ms.saturating_sub(COUNTED_MS);
        let before = month.saturating_sub(COUNTED_MS);
        Ok((counts(month, now_ms), counts(before, month)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 60 * 60 * 1000;

    fn yes(at_ms: u64) -> Yes {
        Yes {
            words: "sure, she's the one at home".into(),
            thing: "the plumber's number".into(),
            who_for: vec!["Sam".into()],
            chat: Some("signal:sam".into()),
            at_ms,
        }
    }

    #[test]
    fn yeses_gather_under_one_reason_and_being_put_right_starts_the_count_again() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open(&dir.path().join("arc.db")).unwrap();
        let first = arc.keep_yes(yes(1), Some("It's for the house."), None);
        let id = first.unwrap().id;
        arc.keep_yes(yes(2), Some("it's for the house"), None)
            .unwrap();
        assert!(!arc.agreed().unwrap()[0].may_go_ahead());
        let third = arc.keep_yes(yes(3), None, Some(&id)).unwrap();
        assert!(third.may_go_ahead() && third.id == id);
        assert!(arc.put_right(&id, 4).unwrap());
        let after = arc.keep_yes(yes(5), None, Some(&id)).unwrap();
        assert_eq!((after.times(), after.may_go_ahead()), (1, false));
        assert_eq!(arc.agreed().unwrap().len(), 1);
    }

    #[test]
    fn a_yes_without_a_reason_waits_for_one_and_then_joins_it() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open(&dir.path().join("arc.db")).unwrap();
        let bare = arc.keep_yes(yes(1), None, None).unwrap();
        for at in 2..4 {
            arc.keep_yes(yes(at), Some("It's for the house"), None)
                .unwrap();
        }
        assert!(arc.agreed().unwrap().iter().all(|a| !a.may_go_ahead()));
        let joined = arc.give_reason(&bare.id, "It's for the house").unwrap();
        assert!(joined.unwrap().may_go_ahead());
        assert_eq!(arc.agreed().unwrap().len(), 1);
        // The same words again change nothing.
        let id = arc.agreed().unwrap()[0].id.clone();
        arc.give_reason(&id, "It's for the house").unwrap();
        assert_eq!(arc.agreed().unwrap()[0].times(), 3);
    }

    #[test]
    fn a_yes_taken_back_leaves_no_words_and_the_last_takes_its_reason_along() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open(&dir.path().join("arc.db")).unwrap();
        let id = arc.keep_yes(yes(1), Some("House"), None).unwrap().id;
        arc.keep_yes(yes(2), Some("House"), None).unwrap();
        assert!(arc.take_back_yes(&id, Some(1)).unwrap());
        assert!(!arc.take_back_yes(&id, Some(1)).unwrap());
        assert_eq!(arc.agreed().unwrap()[0].yeses, [yes(2)]);
        assert!(arc.take_back_yes(&id, None).unwrap());
        assert!(arc.agreed().unwrap().is_empty());
        assert!(!arc.put_right(&id, 3).unwrap());
    }

    #[test]
    fn the_counts_compare_a_month_with_the_one_before() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open(&dir.path().join("arc.db")).unwrap();
        let id = arc.keep_yes(yes(1), Some("House"), None).unwrap().id;
        let now = 100 * DAY;
        arc.put_right(&id, now - 40 * DAY).unwrap();
        let what = WentAhead {
            thing: "the boiler man's number".into(),
            who_for: vec!["Sam".into()],
            at_ms: now - DAY,
        };
        arc.went_ahead(&id, what).unwrap();
        // What was counted outlives the yes it came from.
        arc.take_back_yes(&id, None).unwrap();
        let (month, before) = arc.agreed_counts(now).unwrap();
        assert_eq!((month.went_ahead, month.put_right), (1, 0));
        assert_eq!((before.went_ahead, before.put_right), (0, 1));
    }
}
