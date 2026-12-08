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

mod backoff;
mod bundle;
mod error;
mod export;
mod import;
mod jobs;
mod journals;
mod runtime;
mod schema;
mod store;
mod util;

pub use backoff::{BackoffDecision, BackoffPolicy};
pub use bundle::{ENGINE_V2, RollbackReceipt, assert_state_ignored, rollback_to_v1};
pub use error::{ArcError, Result};
pub use export::{
    DebouncedSnapshotExporter, ExportOptions, ExportReceipt, SUMMARY_FILE, export_snapshots,
    export_snapshots_with_options, rebuild_from_snapshots,
};
pub use import::{
    Diagnostic, IMPORTER_VERSION, ImportReceipt, RECEIPT_NAME, find_v1_locks, import_v1_arc,
};
pub use jobs::{JobRecord, JobStatus, NewJob};
pub use journals::{
    AttemptOutcome, InboundEvent, InboundOutcome, OperatorResolution, ReconcileResult,
    RecoveryDecision, ReplayTurn, SideEffectAttempt, SideEffectRecord, SideEffectRecovery,
    SideEffectStatus, TurnAttempt, TurnRecovery, TurnStart, TurnStatus,
};
pub use runtime::{NoticeDecision, NoticePolicy};
pub use schema::SCHEMA_VERSION;
pub use store::{
    ArcStore, KIND_CARES, KIND_COMMITMENTS, KIND_CONTEXT_LOSS_SENTINEL, KIND_EPISODES,
    KIND_EVOLUTION_CASES, KIND_HABIT_RECEIPTS, KIND_HABITS, KIND_INTENTIONS, KIND_OBLIGATIONS,
    KIND_OBLIGATIONS_INNER, KIND_PACKETS, KIND_PRESENCE, KIND_SCHEDULED_TASKS, Lane, Record,
    Records, TYPED_KINDS, Tx, bundle_db_path,
};
pub use util::day_from_ms;
