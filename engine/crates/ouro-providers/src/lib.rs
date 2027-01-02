//! Provider adapters for the Ouroboros v2 engine. Every adapter implements
//! `ouro_core::exec::ModelExecutor`, really streams (`stream: true`) over a blocking
//! [`transport::HttpTransport`], and converts its wire format to `ModelEvent`s.

pub mod anthropic;
pub mod catalog;
pub mod chat;
pub mod copilot;
mod discovery;
pub mod factory;
pub mod failover;
pub mod media;
mod minimax;
pub mod prices;
mod refusal_fallback;
pub mod responses;
pub mod retry;
mod silent_chat;
pub mod sse;
pub mod transport;
pub mod wire;

pub use anthropic::{AnthropicConfig, AnthropicProvider};
pub use catalog::{
    CatalogStatus, DiscoveryConfig, EndpointFamily, Field, FieldSource, ModelCatalog, ModelInfo,
    model_context_window, negotiate_effort, output_limit,
};
pub use chat::{
    AuthScheme, AzureConfig, MaxTokensField, OpenAiCompatConfig, OpenAiCompatibleProvider,
};
pub use copilot::{
    COPILOT_SEARCH_MODELS, CopilotAuth, CopilotConfig, CopilotProvider, CopilotSearchHit,
    DEFAULT_COPILOT_BASE_URL, DEFAULT_COPILOT_INTEGRATION_ID, DEFAULT_COPILOT_TOKEN_EXCHANGE_URL,
    is_sign_in_turned_away, parse_copilot_search, token_end,
};
pub use factory::{BuildContext, ProviderSettings, build_executor, model_catalog};
pub use failover::{FailoverChain, FailoverEntry, FailoverTransition};
pub use responses::{OpenAiResponsesProvider, ResponsesConfig};
pub use retry::{
    RecordingSleeper, RetryPolicy, RetryingExecutor, Sleeper, ThreadSleeper, is_retryable,
};
pub use sse::{SseEvent, SseParser, SseReader};
pub use transport::{
    FakeResponse, FakeTransport, HttpRequest, HttpResponse, HttpTransport, TransportConfig,
    TransportError, UreqTransport,
};
pub use wire::{
    MAX_RETRY_AFTER_MS, map_http_error, map_http_error_at, parse_http_date_ms,
    quota_retry_after_ms, retry_after_hint_ms, retry_after_ms_at,
};
