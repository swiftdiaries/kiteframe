use std::sync::Arc;

use crate::{
    AnthropicMessagesClient, AnthropicMessagesConfig, ModelClient, ModelError, ResponsesClient,
    ResponsesConfig,
};

/// The one model API a deployment talks to.
#[derive(Clone, Debug)]
pub enum ModelProviderConfig {
    OpenAiResponses(ResponsesConfig),
    AnthropicMessages(AnthropicMessagesConfig),
}

impl ModelProviderConfig {
    /// Builds the client for the configured API, rejecting invalid settings.
    pub fn connect(self) -> Result<Arc<dyn ModelClient>, ModelError> {
        Ok(match self {
            Self::OpenAiResponses(config) => Arc::new(ResponsesClient::new(config)?),
            Self::AnthropicMessages(config) => Arc::new(AnthropicMessagesClient::new(config)?),
        })
    }
}
