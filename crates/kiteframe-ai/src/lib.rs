//! Stateless model provider clients.
//!
//! Callers speak one transcript format: OpenAI Responses items, which Kiteframe
//! persists and replays. Each module under [`api`] implements one wire protocol
//! and translates to and from that format, so the rest of Kiteframe does not
//! know which provider answered.

mod api;
mod api_key;
mod connection;
mod provider;
mod tool_names;
mod tool_output;
mod types;

pub use api::anthropic_messages::{AnthropicMessagesClient, AnthropicMessagesConfig};
pub use api::openai_responses::{ResponsesClient, ResponsesConfig};
pub use api_key::ApiKey;
pub use provider::ModelProviderConfig;
pub use types::{
    ModelClient, ModelError, ModelErrorKind, ModelRequest, ModelResponse, ModelResponseItemKind,
};
