//! Mind layer of Ouroboros v2: bundle loading, prompt assembly and budgeting, compaction.
//!
//! Depends only on `ouro-core`: models are reached through `ModelExecutor`, tools through
//! `ToolExecutor`, so this crate stays below the provider and tool layers.

pub mod budget;
pub mod bundle;
pub mod compaction;
pub mod desk;
pub mod diagnostics;
pub mod extract;
mod fsutil;
mod migration;
pub mod prompt;
pub mod testing;
pub mod transcript;

pub use budget::{BudgetReport, BudgetState, ContextBudget, DEFAULT_CONTEXT_WINDOW};
pub use bundle::{
    AgentConfig, Bundle, BundleError, BundleMeta, ContextSettings, Habit, Lane, LaneName,
    PSYCHE_FILES, PresenceConfig, PsycheFile, SenseConfig, ShellConfig, ShellNetworkMode, Skill,
    VaultCoordinates, expand_tilde,
};
pub use compaction::{
    BEFORE_TRIM_TOOLS, CompactionConfig, CompactionContext, CompactionError, CompactionReport,
    Compactor, FallbackReason, FlushOutcome, FlushReport, PassReport, RefusedCall, Truncation,
};
pub use desk::{DeskEntry, DeskError, DeskKind, DeskRecord};
pub use diagnostics::{Diagnostic, RepairActor, Severity};
pub use prompt::{AssembledPrompt, CacheBreakpoints, PromptInput, ToolCatalogBreakpoint, assemble};
pub use transcript::{FileTranscriptSink, MemoryTranscriptSink, TranscriptError, TranscriptSink};
