//! Provider adapters for the Ouroboros v2 engine. Every adapter implements
//! `ouro_core::exec::ModelExecutor`, really streams (`stream: true`) over a blocking
//! [`transport::HttpTransport`], and converts its wire format to `ModelEvent`s.

pub mod anthropic;
pub mod catalog;
pub mod chat;
pub mod copilot;
pub mod factory;
pub mod failover;
pub mod media;
pub mod responses;
pub mod sse;
pub mod transport;
pub mod wire;

pub use anthropic::{AnthropicConfig, AnthropicProvider, RetryTrace};
pub use catalog::{
    CatalogStatus, DiscoveryConfig, EndpointFamily, Field, FieldSource, ModelCatalog, ModelInfo,
    clamp_max_tokens, model_context_window, negotiate_effort,
};
pub use chat::{
    AuthScheme, AzureConfig, MaxTokensField, OpenAiCompatConfig, OpenAiCompatibleProvider,
};
pub use copilot::{
    CopilotAuth, CopilotConfig, CopilotProvider, DEFAULT_COPILOT_BASE_URL,
    DEFAULT_COPILOT_INTEGRATION_ID, DEFAULT_COPILOT_TOKEN_EXCHANGE_URL,
};
pub use factory::{BuildContext, ProviderSettings, build_executor};
pub use failover::{AccountPool, FailoverChain, FailoverEntry, FailoverTransition, PooledExecutor};
pub use responses::{OpenAiResponsesProvider, ResponsesConfig};
pub use sse::{SseEvent, SseParser, SseReader};
pub use transport::{
    FakeResponse, FakeTransport, HttpRequest, HttpResponse, HttpTransport, TransportConfig,
    TransportError, UreqTransport,
};
pub use wire::{map_http_error, quota_retry_after_ms};
