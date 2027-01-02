//! `ouro-arc`: the Ouroboros v2 continuity store.
//!
//! * [`ArcStore`]: one SQLite WAL database (`state/ouro.db`) with generation-checked (CAS)
//!   records, inbound/turn-attempt/side-effect journals, approvals (the `ouro_core`
//!   [`ApprovalStore`](ouro_core::policy::ApprovalStore)), notice dedup/rate limits, counters
//!   and a persistent background-job registry.
//! * [`import_v1_arc`] / [`rollback_to_v1`]: lossless, idempotent v1 `arc/` migration with a
//!   rollback that leaves original files byte-identical.
//! * [`export_snapshots`] / [`rebuild_from_snapshots`]: the deterministic, git-synced `arc/`
//!   snapshot and its second-machine rebuild; [`assert_state_ignored`] guards `state/`.
//! * [`ArcStore::backup_to`] / [`ArcStore::online_backup`]: a verified, single-file copy of the
//!   live database taken while the daemon keeps writing, with SHA-256, `PRAGMA integrity_check`
//!   and retention under `state/backups/`.

mod backoff;
mod backup;
mod bundle;
mod chat_secrets;
pub mod compatibility;
mod error;
mod export;
mod family_requests;
mod fts;
mod habits;
mod import;
mod jobs;
mod journals;
mod lines;
mod machine;
mod machine_work;
mod model_calls;
mod now;
mod owed;
mod pause;
mod places;
mod query;
mod read_budget;
mod receipts;
mod retention;
mod runtime;
mod schedule;
mod schema;
mod store;
mod util;

pub use backoff::{
    BackoffDecision, BackoffPolicy, SideEffectApprovalIdentity, SideEffectPayloadKind,
    StoredSideEffectPayload,
};
pub use backup::{
    BACKUPS_DIR, BackupReceipt, DEFAULT_BACKUP_KEEP, MAX_BACKUP_KEEP, OnlineBackupReceipt,
};
pub use bundle::{
    ENGINE_V2, RollbackReceipt, assert_state_ignored, mark_engine_v2, rollback_to_v1,
    update_bundle_runtime_version,
};
pub use chat_secrets::with_hidden_history;
pub use error::{ArcError, Result};
pub use export::{
    DebouncedSnapshotExporter, ExportOptions, ExportReceipt, SUMMARY_FILE, export_snapshots,
    export_snapshots_with_options, rebuild_from_snapshots,
};
pub use family_requests::{
    FamilyDecision, FamilyRequest, FamilyReview, PendingFamilyRequest, TargetSession, Unanswered,
    family_review_task,
};
pub use fts::{
    Candidates, DEFAULT_MEMORY_LIMIT, FoundAs, HitSource, KIND_DIARY, KIND_FRIENDS,
    KIND_KEPT_WORDS, KIND_NOTES, MAX_LISTED_RECORDS, MAX_MEMORY_LIMIT, MEMORY_INDEXED_SQLITE_KINDS,
    MEMORY_KINDS, MemoryHit, MemorySearchOptions, MemorySyncReceipt, build_fts_query_candidates,
    closed_ms, created_ms, dated_lines, friend_impressions, friend_world_line, hide_secrets,
    lifecycle_open, message_excerpt, record_file_ms, record_time_ms, warning_places,
    without_forgotten,
};
pub use habits::{
    HabitInput, HabitOrigin, HabitSyncReceipt, cuts_habit_header, is_operational_habit_file,
    is_valid_habit_definition, sync_bundle_habits_dir, with_habit_origin,
};
pub use import::{
    Diagnostic, IMPORTER_VERSION, ImportReceipt, RECEIPT_NAME, find_v1_locks, import_v1_arc,
};
pub use jobs::{
    JobMonitor, JobRecord, JobStatus, KIND_HAND_OFFS, KIND_JOB_MONITORS, LeftOut, MonitorEnd,
    MonitorWake, NewJob, TASK_PAUSED, TASK_WATCHING, WakeOn, WatchPosition, events_log_path,
};
pub use journals::{
    ApprovalStop, AttemptOutcome, CallMade, ForwardedReminder, HAS_STEPPED, InboundEvent,
    InboundOutcome, PeerWait, RecentTurn, ReconcileResult, RecoveryDecision, Refusal,
    ReminderHandoffs, ReminderRelay, ReplayTurn, SENT_ELSEWHERE, SideEffectAttempt,
    SideEffectRecord, SideEffectRecovery, SideEffectStatus, SideEffectWithPayloadOutcome,
    TurnAttempt, TurnRecovery, TurnStart, TurnStatus, chat_id,
};
pub use machine::UNKNOWN_MACHINE;
pub use machine_work::{LEFT_ELSEWHERE, MachineWork, WatchWork};
pub use model_calls::{CallTokens, JobHour, ModelCallRow, Spent};
pub use now::{
    Answer, Mark, Moment, MomentKind, RunningInbound, SAID_SQL, Span, UNIFIED_THREAD_TRANSPORTS,
    UnconfirmedSend, hide_numbers, without_number,
};
pub use owed::{
    ALONE, HEARD_BY_EVERY_COPY, OWED_REPLAY_PREFIX, OwedChat, OwedMessage, REPLY_NOT_SENT,
    REPLY_UNCONFIRMED, SIDE_TURN_PREFIX, answered_sql, answers,
};
pub use pause::{pause_beside_db, save_pause_beside_db};
pub use places::{Place, Source};
pub use query::{
    CompactReceipt, DEFAULT_QUERY_MAX_BYTES, DEFAULT_QUERY_MAX_ROWS, DbStats, MAX_QUERY_BYTES_CAP,
    MAX_QUERY_ROWS_CAP, QUERYABLE_TABLES, QueryOptions, ReadOnlyQueryResult, TABLES_IN_WORDS,
    TableLookupFilter, database_footprint, inspect_db_stats, preview_flight_events,
    query_readonly_sql, query_readonly_table, resolve_queryable_table,
};
pub use read_budget::{DAEMON_STATUS_READ_LIMIT, ReadBudget, STATUS_READ_LIMIT};
pub use retention::{HistoryCompaction, history_writer, scheduled_history, session_file_stem};
pub use runtime::{
    ChatNote, FencedHistoryCommit, NoticeDecision, NoticePolicy, OutboundHistoryCommit,
    SessionHistoryTail, SessionHistoryWriteError, StoredSessionHistory,
};
pub use schedule::{
    ClaimedScheduledTask, CronExpr, HabitDue, HabitReceipt, PeerDoctorWake, PeerWarning,
    ScheduleExpr, ScheduledTask, UNANSWERED_WAKE, UtcDateTime, Written,
    extract_habit_after_activity_ms, extract_habit_last_run_ms, extract_habit_schedule_str,
    extract_habit_status, format_iso8601_utc, parse_interval_ms, parse_iso8601_utc_ms,
    start_of_utc_day_ms, utc_from_ms,
};
pub use schema::SCHEMA_VERSION;
pub use store::{
    ArcStore, KIND_CARES, KIND_CONTEXT_LOSS_SENTINEL, KIND_EPISODES, KIND_EVOLUTION_CASES,
    KIND_HABIT_RECEIPTS, KIND_HABITS, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER, KIND_PACKETS,
    KIND_PRESENCE, KIND_SCHEDULED_TASKS, Lane, OnTrial, Record, Records, TYPED_KINDS, Tx,
    bundle_db_path, not_live_db,
};
pub use store::{KIND_DECLINED_PARTS, KIND_MODEL_BLOCKS, PRIVATE_STATE, close_state};
pub use util::day_from_ms;
