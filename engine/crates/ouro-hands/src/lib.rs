//! `ouro-hands`: everything the agent does to the world. Built-in tools (shell with
//! restart-surviving background jobs, filesystem, web, search, vision, sub-agent tools) and the
//! Agent Plugins 1.0 loader with its embedded skills.

pub mod alarms;
mod amazon;
mod diagnose;
pub mod fs;
mod github;
mod grep;
pub mod hackamore;
pub mod jobs;
mod monitor;
pub use monitor::{Request as MonitorRequest, Settings as WatchSettings};
pub mod patch;
mod plain;
pub mod plugins;
pub mod search;
pub mod shell;
pub mod skills;
mod text;
pub mod toolset;
mod vault_pipe;
pub mod vision;
pub mod web;

pub use fs::{FsTools, InOwnName, Place, RunsFor, chat_of, listed, made_in};
pub use jobs::{JobError, JobManager};
pub use patch::{FileChangeKind, PatchSummary, PatchTools, TouchedFile};
pub use search::{
    ENV_BRAVE_SEARCH_API_KEY, ENV_TAVILY_API_KEY, HostedSearch, SearchBackend, SearchHit,
    SearchHttpClient, SearchHttpResponse, SearchKeyProvider, WebSearchResponse, WebSearchTools,
    parse_wikipedia_json,
};
pub use shell::{ApartFor, AsksApart, COMMAND_OUTPUT, RunsApart, ShellTools, wait_for};
pub use skills::{LenientSkillsLoad, SkillTools, load_bundle_skills_lenient, parse_legacy_skill};
pub use toolset::{CompositeTools, base_tools, with_subagents};
pub use vision::VisionTools;
pub use web::WebTools;
