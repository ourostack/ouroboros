#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod approved_call_waits;
mod backup_model;
mod blank_fields;
mod boot;
mod capabilities;
mod child_registry;
mod control_api;
mod copies;
#[path = "common/copy_repos.rs"]
mod copy_repos;
mod costs;
mod daemon_cache_and_context;
mod daily_read;
mod declined;
mod events;
mod experiments;
mod family_shell;
mod guest_reads;
mod hand_off;
mod hot_reload_and_hooks;
mod imessage_restart;
mod lanes_reminders_checkpoints;
mod live_steer_and_continuity;
mod mail_sender;
mod mcp_contract_revalidation;
mod mcp_pays_once;
mod mcp_resilience;
mod mcp_sampling;
mod models_switch;
mod monitors;
mod one_being;
mod outside_words;
mod owed_inbound;
#[path = "../../../test-support/patience.rs"]
mod patience;
mod peers;
mod personal_continuity;
mod proactive_send;
mod process_leases;
#[path = "common/quiet_looks.rs"]
mod quiet_looks;
mod reading_the_room;
mod restart_resumes_turns;
mod scheduled_turns_side_by_side;
mod scheduler;
mod scheduler_config_wiring;
mod scheduler_hot_reload;
mod search_memory_friend;
mod second_look;
mod send_message_attachments;
mod sent_message_status;
mod session_scratch;
mod set_effort;
mod shown_here;
#[cfg(target_os = "macos")]
mod sign_ins;
#[cfg(unix)]
#[path = "../../../test-support/slow_git.rs"]
mod slow_git;
mod slow_looks;
mod state_upkeep;
mod stray_posts;
mod surface_usage;
mod tasks_run_on_time;
mod teams_endpoint;
#[path = "common/turn_watchdog.rs"]
mod turn_watchdog;
mod two_sign_ins;
mod version_notice;
mod voice_call;
mod waits_for_a_credential;
mod what_only_a_person_can_do;
mod whereabouts;
