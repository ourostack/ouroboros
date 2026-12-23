//! Which machine this database is on. The database remembers it, so one copied to another
//! machine is known as copied: what it already held stays the first machine's.

use crate::error::Result;
use crate::store::{ArcStore, Tx};
use rusqlite::{OptionalExtension, params};
use std::path::Path;

const MACHINE: &str = "machine";

impl ArcStore {
    /// The machine this database is on, once [`Self::set_machine`] has said.
    pub fn machine(&self) -> Option<String> {
        self.transaction(remembered).ok().flatten()
    }

    /// Says that this database is now on `machine`. The rows that don't say who made them become
    /// the machine's it was on before. One that never knew its machine was on this one, unless
    /// its first job ran from a folder this machine doesn't have: then nobody can tell whose its
    /// rows are, and they stay without a machine until another copy says.
    pub fn set_machine(&self, machine: &str) -> Result<()> {
        self.transaction(|tx| {
            let before = remembered(tx)?;
            if before.as_deref() == Some(machine) {
                return Ok(());
            }
            let made_by = match before {
                None if !came_from_elsewhere(tx)? => Some(machine.to_string()),
                before => before,
            };
            if let Some(made_by) = made_by {
                tx.conn().execute(
                    "UPDATE scheduled_tasks SET body = json_set(body, '$.machine_id', ?1), \
                     generation = generation + 1 WHERE json_extract(body, '$.machine_id') IS NULL",
                    params![made_by],
                )?;
            }
            tx.conn().execute(
                "INSERT INTO runtime_blobs (key, body) VALUES (?1, json_quote(?2)) \
                 ON CONFLICT(key) DO UPDATE SET body = excluded.body, generation = generation + 1",
                params![MACHINE, machine],
            )?;
            Ok(())
        })
    }
}

fn remembered(tx: &Tx<'_>) -> Result<Option<String>> {
    Ok(tx
        .conn()
        .query_row(
            "SELECT json_extract(body, '$') FROM runtime_blobs WHERE key = ?1",
            params![MACHINE],
            |r| r.get(0),
        )
        .optional()?)
}

/// Whether the first job on record kept its log (`<bundle>/state/jobs/<job>/out.log`) in a
/// bundle folder that isn't on this machine.
fn came_from_elsewhere(tx: &Tx<'_>) -> Result<bool> {
    let log: Option<String> = tx
        .conn()
        .query_row(
            "SELECT log_path FROM jobs ORDER BY rowid LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let bundle = log
        .as_deref()
        .and_then(|log| Path::new(log).ancestors().nth(4));
    Ok(bundle.is_some_and(|b| b.is_absolute() && !b.exists()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NewJob, ScheduledTask};
    use serde_json::json;

    fn task(store: &ArcStore, id: &str, machine: Option<String>) {
        let task: ScheduledTask = serde_json::from_value(json!({
            "id": id, "title": id, "prompt": id, "schedule": "1h", "next_run_ms": 1,
            "last_run_ms": null, "enabled": true, "one_shot": false, "status": "active",
            "machine_id": machine,
        }))
        .unwrap();
        store.create_scheduled_task(&task).unwrap();
    }

    fn made_by(store: &ArcStore, id: &str) -> Option<String> {
        let task = store.get_scheduled_task(id).unwrap().unwrap();
        task.body.machine_id
    }

    fn job(store: &ArcStore, log: &Path) {
        store
            .register_job(&NewJob {
                job_id: "job-1".into(),
                pid: 1,
                pgid: None,
                start_time_ns: 0,
                command: "true".into(),
                sandbox_profile: "none".into(),
                log_path: log.to_string_lossy().into_owned(),
            })
            .unwrap();
    }

    #[test]
    fn a_copied_database_keeps_its_rows_for_the_machine_it_was_on() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        assert_eq!(store.machine(), None);
        task(&store, "before-the-record", None);
        job(&store, &dir.path().join("state/jobs/job-1/out.log"));
        store.set_machine("old").unwrap();
        assert_eq!(made_by(&store, "before-the-record").as_deref(), Some("old"));

        task(&store, "by-an-older-build", None);
        store.set_machine("new").unwrap();
        task(&store, "made-after", store.machine());
        store.set_machine("new").unwrap();
        assert_eq!(made_by(&store, "by-an-older-build").as_deref(), Some("old"));
        assert_eq!(made_by(&store, "made-after").as_deref(), Some("new"));
    }

    #[test]
    fn a_database_whose_first_job_ran_in_a_folder_not_here_leaves_its_rows_unclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        task(&store, "whose", None);
        let gone = dir.path().join("another-home/twin.ouro");
        job(&store, &gone.join("state/jobs/job-1/out.log"));
        store.set_machine("new").unwrap();
        assert_eq!(made_by(&store, "whose"), None);
        assert_eq!(store.machine().as_deref(), Some("new"));
    }
}
