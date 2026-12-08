//! Persistent background-job registry. A daemon restart marks jobs whose process is gone
//! as `dead` instead of leaving them `running` forever.

use crate::error::{ArcError, Result};
use crate::store::ArcStore;
use crate::util::{from_i64, to_i64};
use rusqlite::{OptionalExtension, params};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Exited,
    Dead,
    Killed,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Running => "running",
            JobStatus::Exited => "exited",
            JobStatus::Dead => "dead",
            JobStatus::Killed => "killed",
        }
    }

    fn parse(s: &str, id: &str) -> Result<Self> {
        Ok(match s {
            "running" => JobStatus::Running,
            "exited" => JobStatus::Exited,
            "dead" => JobStatus::Dead,
            "killed" => JobStatus::Killed,
            other => {
                return Err(ArcError::CorruptRow {
                    table: "jobs".into(),
                    id: id.into(),
                    detail: format!("unknown status `{other}`"),
                });
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewJob {
    pub job_id: String,
    pub pid: u32,
    pub pgid: Option<u32>,
    /// Process start time, so a reused pid is not mistaken for the original process.
    pub start_time_ns: u64,
    pub command: String,
    pub sandbox_profile: String,
    pub log_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRecord {
    pub job_id: String,
    pub pid: u32,
    pub pgid: Option<u32>,
    pub start_time_ns: u64,
    pub command: String,
    pub sandbox_profile: String,
    pub status: JobStatus,
    pub exit_code: Option<i32>,
    pub log_path: String,
    pub generation: u64,
}

type JobRow = (
    String,
    i64,
    Option<i64>,
    i64,
    String,
    String,
    String,
    Option<i32>,
    String,
    i64,
);

const JOB_COLS: &str = "job_id, pid, pgid, start_time_ns, command, sandbox_profile, status, \
                        exit_code, log_path, generation";

fn read_job(r: &rusqlite::Row<'_>) -> rusqlite::Result<JobRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
        r.get(9)?,
    ))
}

fn build_job(row: JobRow) -> Result<JobRecord> {
    let (job_id, pid, pgid, start, command, profile, status, exit_code, log_path, generation) = row;
    let narrow = |v: i64, col: &str| -> Result<u32> {
        u32::try_from(from_i64(v, "jobs", &job_id, col)?).map_err(|_| ArcError::CorruptRow {
            table: "jobs".into(),
            id: job_id.clone(),
            detail: format!("`{col}` out of range"),
        })
    };
    Ok(JobRecord {
        pid: narrow(pid, "pid")?,
        pgid: pgid.map(|v| narrow(v, "pgid")).transpose()?,
        start_time_ns: from_i64(start, "jobs", &job_id, "start_time_ns")?,
        status: JobStatus::parse(&status, &job_id)?,
        generation: from_i64(generation, "jobs", &job_id, "generation")?,
        command,
        sandbox_profile: profile,
        exit_code,
        log_path,
        job_id,
    })
}

impl ArcStore {
    pub fn register_job(&self, job: &NewJob) -> Result<()> {
        self.transaction(|tx| {
            tx.conn().execute(
                "INSERT INTO jobs (job_id, pid, pgid, start_time_ns, command, sandbox_profile, \
                 status, log_path, generation) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'running', ?7, 1)",
                params![
                    job.job_id,
                    job.pid,
                    job.pgid,
                    to_i64(job.start_time_ns, "start_time_ns")?,
                    job.command,
                    job.sandbox_profile,
                    job.log_path
                ],
            )?;
            Ok(())
        })
    }

    pub fn get_job(&self, job_id: &str) -> Result<Option<JobRecord>> {
        self.transaction(|tx| {
            tx.conn()
                .query_row(
                    &format!("SELECT {JOB_COLS} FROM jobs WHERE job_id = ?1"),
                    params![job_id],
                    read_job,
                )
                .optional()?
                .map(build_job)
                .transpose()
        })
    }

    pub fn list_jobs(&self, status: Option<JobStatus>) -> Result<Vec<JobRecord>> {
        self.transaction(|tx| {
            let mut stmt = tx.conn().prepare(&format!(
                "SELECT {JOB_COLS} FROM jobs WHERE (?1 IS NULL OR status = ?1) ORDER BY job_id"
            ))?;
            let rows = stmt
                .query_map(params![status.map(JobStatus::as_str)], read_job)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows.into_iter().map(build_job).collect()
        })
    }

    /// CAS status change (`exited`, `killed`, ...). Returns the new generation.
    pub fn set_job_status(
        &self,
        job_id: &str,
        expected_generation: u64,
        status: JobStatus,
        exit_code: Option<i32>,
    ) -> Result<u64> {
        self.transaction(|tx| {
            let changed = tx.conn().execute(
                "UPDATE jobs SET status = ?1, exit_code = ?2, generation = generation + 1 \
                 WHERE job_id = ?3 AND generation = ?4",
                params![
                    status.as_str(),
                    exit_code,
                    job_id,
                    to_i64(expected_generation, "generation")?
                ],
            )?;
            if changed == 1 {
                return Ok(expected_generation + 1);
            }
            let actual: Option<i64> = tx
                .conn()
                .query_row(
                    "SELECT generation FROM jobs WHERE job_id = ?1",
                    params![job_id],
                    |r| r.get(0),
                )
                .optional()?;
            match actual {
                Some(g) => Err(ArcError::Conflict {
                    kind: "jobs".into(),
                    id: job_id.into(),
                    expected: expected_generation,
                    actual: from_i64(g, "jobs", job_id, "generation")?,
                }),
                None => Err(ArcError::NotFound {
                    kind: "jobs".into(),
                    id: job_id.into(),
                }),
            }
        })
    }

    /// Restart reconciliation: every `running` job for which `is_alive` is false becomes
    /// `dead`. Returns the ids marked dead, in id order.
    pub fn mark_orphans_dead(&self, is_alive: &dyn Fn(&JobRecord) -> bool) -> Result<Vec<String>> {
        self.transaction(|tx| {
            let mut stmt = tx.conn().prepare(&format!(
                "SELECT {JOB_COLS} FROM jobs WHERE status = 'running' ORDER BY job_id"
            ))?;
            let rows = stmt
                .query_map([], read_job)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(stmt);
            let mut dead = Vec::new();
            for row in rows {
                let job = build_job(row)?;
                if !is_alive(&job) {
                    tx.conn().execute(
                        "UPDATE jobs SET status = 'dead', generation = generation + 1 \
                         WHERE job_id = ?1",
                        params![job.job_id],
                    )?;
                    dead.push(job.job_id);
                }
            }
            Ok(dead)
        })
    }
}
