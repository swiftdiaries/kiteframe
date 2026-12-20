//! The OpenAI Responses API (`POST {base_url}/responses`).
//!
//! Requests and responses already use Kiteframe's transcript format, so this
//! module forwards items unchanged and only checks the ones Kiteframe acts on.

use std::{collections::BTreeSet, time::Duration};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::{
    ApiKey, ModelClient, ModelError, ModelRequest, ModelResponse,
    connection::{Connection, send_json},
};

/// Deployment-owned connection settings for a Responses-compatible provider.
#[derive(Clone, Debug)]
pub struct ResponsesConfig {
    connection: Connection,
}

impl ResponsesConfig {
    pub fn new(
        base_url: impl AsRef<str>,
        api_key: ApiKey,
        model: impl Into<String>,
        timeout: Duration,
        max_response_item_bytes: usize,
    ) -> Self {
        Self {
            connection: Connection::new(base_url, api_key, model, timeout, max_response_item_bytes),
        }
    }
}

#[derive(Debug)]
pub struct ResponsesClient {
    connection: Connection,
    client: reqwest::Client,
}

impl ResponsesClient {
    pub fn new(config: ResponsesConfig) -> Result<Self, ModelError> {
        let client = config.connection.http_client()?;
        Ok(Self {
            connection: config.connection,
            client,
        })
    }

    pub async fn respond(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
        <Self as ModelClient>::respond(self, request).await
    }

    fn request_body(&self, request: ModelRequest) -> Value {
        json!({
            "model": self.connection.model,
            "instructions": request.instructions,
            "input": request.input,
            "tools": request.tools,
            "tool_choice": "auto",
            "store": false,
        })
    }

    fn parse_response(&self, response: Value) -> Result<ModelResponse, ModelError> {
        if response.get("status").and_then(Value::as_str) == Some("incomplete") {
            return Err(ModelError::Protocol("response is incomplete".to_owned()));
        }
        let output = response
            .get("output")
            .and_then(Value::as_array)
            .ok_or_else(|| ModelError::Protocol("missing array output".to_owned()))?;
        if output.is_empty() {
            return Err(ModelError::Protocol("output must not be empty".to_owned()));
        }

        let mut call_ids = BTreeSet::new();
        for item in output {
            self.connection.check_item_size(item)?;
            validate_known_item(item, &mut call_ids)?;
        }
        Ok(ModelResponse {
            items: output.clone(),
        })
    }
}

#[async_trait]
impl ModelClient for ResponsesClient {
    async fn respond(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
        let body = send_json(
            self.client
                .post(self.connection.endpoint("responses")?)
                .bearer_auth(self.connection.api_key.expose())
                .json(&self.request_body(request)),
        )
        .await?;
        self.parse_response(body)
    }
}

fn validate_known_item(item: &Value, call_ids: &mut BTreeSet<String>) -> Result<(), ModelError> {
    if !item.is_object() {
        return Err(ModelError::Protocol(
            "output item must be an object".to_owned(),
        ));
    }
    let Some(kind) = item.get("type").and_then(Value::as_str) else {
        return Err(ModelError::Protocol(
            "output item is missing string type".to_owned(),
        ));
    };
    if kind != "function_call" {
        return Ok(());
    }
    let call_id = required_string(item, "call_id")?;
    required_string(item, "name")?;
    let arguments = required_string(item, "arguments")?;
    serde_json::from_str::<Value>(arguments)
        .map_err(|_| ModelError::Protocol("function_call arguments must be JSON".to_owned()))?;
    if !call_ids.insert(call_id.to_owned()) {
        return Err(ModelError::Protocol(format!(
            "duplicate function call id: {call_id}"
        )));
    }
    Ok(())
}

fn required_string<'a>(item: &'a Value, field: &str) -> Result<&'a str, ModelError> {
    item.get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ModelError::Protocol(format!("function_call is missing string {field}")))
}
