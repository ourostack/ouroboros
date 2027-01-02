//! Which machine this database is on. The database remembers it, so one copied to another
//! machine is known as copied: what it already held stays the first machine's.

use crate::error::Result;
use crate::schema::MADE_ON_A_MACHINE;
use crate::store::{ArcStore, Tx};
use rusqlite::{OptionalExtension, params};
use std::path::Path;

const MACHINE: &str = "machine";

/// Stands for the machine a database came from when it can't say which that was.
pub const UNKNOWN_MACHINE: &str = "another machine";

impl ArcStore {
    /// The machine this database is on, once [`Self::set_machine`] has said.
    pub fn machine(&self) -> Option<String> {
        self.read_transaction(remembered).ok().flatten()
    }

    /// Tells whether work that a machine made is another machine's, so that its process, pid and
    /// files are too. Work that doesn't say is this machine's. It reads the store once, up front,
    /// so it can be asked inside a transaction.
    pub fn elsewhere(&self) -> impl Fn(Option<&str>) -> bool + use<> {
        let here = self.machine();
        move |machine| machine.is_some() && here.is_some() && machine != here.as_deref()
    }

    /// Says that this database is now on `machine`. The rows that don't say who made them become
    /// the machine's it was on before. One that never knew its machine was on this one, unless
    /// its first job ran from a folder this machine doesn't have. Then its jobs and turns are
    /// [`UNKNOWN_MACHINE`]'s, as are its watches. Other tasks wait for another copy to say.
    pub fn set_machine(&self, machine: &str) -> Result<()> {
        self.transaction(|tx| {
            let before = remembered(tx)?;
            // An earlier restore may already have marked the jobs and turns
            // foreign, without marking their watches. Event watches have no job.
            let unknown = before.is_none() && came_from_elsewhere(tx)?;
            if unknown
                || tx.conn().query_row(
                    "SELECT EXISTS (SELECT 1 FROM jobs WHERE machine_id = ?1)",
                    [UNKNOWN_MACHINE],
                    |r| r.get(0),
                )?
            {
                tx.conn().execute(
                    "UPDATE scheduled_tasks SET body = json_set(body, '$.machine_id', ?1), \
                     generation = generation + 1 WHERE json_extract(body, '$.machine_id') IS NULL \
                     AND id IN (SELECT id FROM arc_records WHERE kind = 'job_monitors')",
                    [UNKNOWN_MACHINE],
                )?;
            }
            if before.as_deref() == Some(machine) {
                return Ok(());
            }
            let made_by = match before {
                None if !unknown => Some(machine.to_string()),
                before => before,
            };
            for table in MADE_ON_A_MACHINE {
                tx.conn().execute(
                    &format!("UPDATE {table} SET machine_id = ?1 WHERE machine_id IS NULL"),
                    params![made_by.as_deref().unwrap_or(UNKNOWN_MACHINE)],
                )?;
            }
            // A request left for Family is reviewed only where it was left, so it never waits.
            let whose = made_by.as_deref().unwrap_or(UNKNOWN_MACHINE);
            for (table, field, which) in [
                ("runtime_blobs", "$.machine", "key GLOB 'family_request:*'"),
                (
                    "scheduled_tasks",
                    "$.machine_id",
                    "id GLOB 'family-request-*'",
                ),
            ] {
                tx.conn().execute(
                    &format!(
                        "UPDATE {table} SET body = json_set(body, '{field}', ?1), \
                         generation = generation + 1 WHERE {which} \
                         AND json_extract(body, '{field}') IS NULL"
                    ),
                    params![whose],
                )?;
            }
            // The other machine still publishes its events itself. As lines of the shared file, they
            // are published here only when no file has them.
            if made_by.as_deref() != Some(machine) {
                tx.conn().execute(
                    "UPDATE flight_events SET source_path = 'arc/flight-recorder/events/' || day || '.jsonl' \
                     WHERE source_path IS NULL",
                    [],
                )?;
            }
            if let Some(made_by) = &made_by {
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
            crate::family_requests::retire_reviews_over(tx, true)
        })
    }
}

/// Whether a machine's name can be part of a file's name, on every system.
pub(crate) fn names_a_file(machine: &str) -> bool {
    !machine.is_empty()
        && !machine.starts_with('.')
        && machine
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

pub(crate) fn remembered(tx: &Tx<'_>) -> Result<Option<String>> {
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
pub(crate) fn came_from_elsewhere(tx: &Tx<'_>) -> Result<bool> {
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
                start_unix_us: None,
                command: "true".into(),
                sandbox_profile: "none".into(),
                log_path: log.to_string_lossy().into_owned(),
                source: crate::Source::default(),
            })
            .unwrap();
    }

    fn jobs_machine(store: &ArcStore) -> Option<String> {
        store.get_job("job-1").unwrap().unwrap().machine_id
    }

    fn turn(store: &ArcStore, key: &str) {
        let payload = json!({});
        let event = crate::InboundEvent {
            transport: "cli",
            idempotency_key: key,
            payload: &payload,
        };
        store.record_inbound(&event, 1).unwrap();
    }

    #[test]
    fn a_database_an_older_build_used_again_still_says_whose_work_is_whose() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        assert_eq!(store.schema_version().unwrap(), 7, "older builds open it");
        store.set_machine("old").unwrap();
        // The older build fills in no machine.
        job(&store, &dir.path().join("state/jobs/job-1/out.log"));
        let db = rusqlite::Connection::open(store.path()).unwrap();
        db.execute("UPDATE jobs SET machine_id = NULL", []).unwrap();
        store.set_machine("old").unwrap();
        assert!(!store.elsewhere()(jobs_machine(&store).as_deref()));
        store.set_machine("new").unwrap();
        assert_eq!(jobs_machine(&store).as_deref(), Some("old"));

        // A database from before the column gets it at the version it has.
        db.execute_batch("ALTER TABLE jobs DROP COLUMN machine_id")
            .unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        assert_eq!(jobs_machine(&store), None);
        assert_eq!(store.schema_version().unwrap(), 7);
    }

    #[test]
    fn a_message_that_failed_before_the_copy_is_owed_where_it_came_in() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        store.set_machine("old").unwrap();
        for sense in ["teams", "imessage"] {
            let payload = json!({"sense_id": sense, "params": {
                "conversation_id": "c1", "content_blocks": [{"kind": "text", "text": "hi"}]}});
            let event = crate::InboundEvent {
                transport: sense,
                idempotency_key: sense,
                payload: &payload,
            };
            store.record_inbound(&event, 1).unwrap();
            store.fail_turn(sense, "down", 0).unwrap();
        }
        let owed = || -> Vec<String> {
            let chats = store.owed_inbound(0).unwrap();
            chats.into_iter().map(|c| c.transport).collect()
        };
        assert_eq!(owed(), ["teams", "imessage"]);
        store.set_machine("new").unwrap();
        assert_eq!(owed(), ["imessage"], "every copy hears that one");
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
        assert_eq!(jobs_machine(&store).as_deref(), Some("old"));
        assert!(!store.elsewhere()(Some("old")) && !store.elsewhere()(None));
        turn(&store, "asked-there");

        task(&store, "by-an-older-build", None);
        store.set_machine("new").unwrap();
        task(&store, "made-after", store.machine());
        store.set_machine("new").unwrap();
        assert_eq!(made_by(&store, "by-an-older-build").as_deref(), Some("old"));
        assert_eq!(made_by(&store, "made-after").as_deref(), Some("new"));
        assert!(store.elsewhere()(jobs_machine(&store).as_deref()));
        turn(&store, "asked-here");
        let turns = store.recover_incomplete(3).unwrap().replay;
        let on: Vec<_> = turns.iter().map(|t| t.machine_id.as_deref()).collect();
        assert_eq!(on, [Some("old"), Some("new")]);
        store.begin_turn("asked-there", 3, 2).unwrap();
        let turns = store.recover_incomplete(3).unwrap().replay;
        assert_eq!(
            turns[0].machine_id.as_deref(),
            Some("new"),
            "it runs here now"
        );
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
        assert!(store.elsewhere()(jobs_machine(&store).as_deref()));
        assert_eq!(store.machine().as_deref(), Some("new"));
    }
}
