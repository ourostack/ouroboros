#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod anthropic;
mod blank_text;
mod cache_and_failover;
mod catalog;
mod common;
mod contract;
mod copilot;
mod failover;
mod minimax;
mod openai_chat;
mod output_limit;
mod provider_contract;
mod provider_resilience;
mod responses;
mod silent_chat;
mod ureq_loopback;
