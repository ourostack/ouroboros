//! Mind layer of Ouroboros v2: bundle loading, prompt assembly and budgeting, and context
//! trimming.
//!
//! Depends on `ouro-core` only: models are reached through `ModelExecutor`, tools through
//! `ToolExecutor`, so this crate stays below the provider and tool layers.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

pub mod budget;
pub mod bundle;
pub mod context;
pub mod desk;
pub mod diagnostics;
mod fsutil;
mod migration;
pub mod now;
pub mod origins;
pub mod prompt;
mod scheduler_settings;
pub mod testing;

pub use budget::{BudgetReport, ContextBudget, DEFAULT_CONTEXT_MARGIN, DEFAULT_CONTEXT_WINDOW};
pub use bundle::{
    AgentConfig, Bundle, BundleError, BundleMeta, ContextSettings, GUEST_PSYCHE, Habit, Lane,
    LaneName, PSYCHE_FILES, PsycheFile, SenseConfig, Skill, VaultCoordinates, expand_tilde,
    user_home_dir,
};
pub use context::{TrimReport, trim_messages};
pub use desk::{DeskEntry, DeskError, DeskKind, DeskRecord};
pub use diagnostics::{Diagnostic, RepairActor, Severity};
pub use prompt::{AssembledPrompt, CacheBreakpoints, PromptInput, ToolCatalogBreakpoint, assemble};
pub use scheduler_settings::SchedulerSettings;
