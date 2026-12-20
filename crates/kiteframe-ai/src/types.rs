use async_trait::async_trait;
use serde_json::Value;
use thiserror::Error;

/// One stateless turn sent to the configured provider.
///
/// `input` and `tools` use the OpenAI Responses item and function-tool shapes,
/// which are Kiteframe's persisted transcript format. An input item without a
/// `type` is Kiteframe structured context, such as frame bindings; each API
/// sends it to the model as user text.
#[derive(Clone, Debug)]
pub struct ModelRequest {
    pub instructions: String,
    pub input: Vec<Value>,
    pub tools: Vec<Value>,
}

/// The provider's ordered output as Responses items. Items stay raw so later
/// requests can replay them exactly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelResponse {
    pub items: Vec<Value>,
}

impl ModelResponse {
    #[must_use]
    pub fn item_kind(item: &Value) -> ModelResponseItemKind {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => ModelResponseItemKind::Message,
            Some("refusal") => ModelResponseItemKind::Refusal,
            Some("reasoning") => ModelResponseItemKind::Reasoning,
            Some("function_call") => ModelResponseItemKind::FunctionCall,
            Some("function_call_output") => ModelResponseItemKind::FunctionOutput,
            _ => ModelResponseItemKind::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelResponseItemKind {
    Message,
    Refusal,
    Reasoning,
    FunctionCall,
    FunctionOutput,
    Unknown,
}

#[async_trait]
pub trait ModelClient: Send + Sync {
    async fn respond(&self, request: ModelRequest) -> Result<ModelResponse, ModelError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelErrorKind {
    Configuration,
    RateLimited,
    Unavailable,
    Timeout,
    Protocol,
}

#[derive(Debug, Error)]
pub enum ModelError {
    #[error("invalid model provider configuration: {0}")]
    Configuration(String),
    #[error("model provider rate limited the request")]
    RateLimited,
    #[error("model provider is unavailable: {0}")]
    Unavailable(String),
    #[error("model provider request timed out")]
    Timeout,
    #[error("invalid model provider exchange: {0}")]
    Protocol(String),
}

impl ModelError {
    #[must_use]
    pub const fn kind(&self) -> ModelErrorKind {
        match self {
            Self::Configuration(_) => ModelErrorKind::Configuration,
            Self::RateLimited => ModelErrorKind::RateLimited,
            Self::Unavailable(_) => ModelErrorKind::Unavailable,
            Self::Timeout => ModelErrorKind::Timeout,
            Self::Protocol(_) => ModelErrorKind::Protocol,
        }
    }
}
