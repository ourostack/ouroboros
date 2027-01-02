//! The hands the daemon holds itself: the daemon's toolset (`tools`, with its
//! sub-agents), memory, chat history, the Mac's Messages chats, configured MCP servers, and the record of what it sent. The rest of the hands (shell, files,
//! web, plugins, skills) are in `ouro-hands`.

pub(crate) mod approved_call;
pub(crate) mod carry_on;
pub(crate) mod chat_history;
pub(crate) mod chat_secrets;
pub(crate) mod contacts;
pub mod desk;
pub(crate) mod friction_issue;
pub(crate) mod held;
pub(crate) mod last_calls;
pub mod mcp_client;
pub mod memory_reader;
pub mod memory_tools;
pub mod messages;
pub mod outbound_record;
pub(crate) mod self_facts;
pub(crate) mod set_effort;
mod shared_login;
pub mod tools;
pub(crate) mod unanswered;
