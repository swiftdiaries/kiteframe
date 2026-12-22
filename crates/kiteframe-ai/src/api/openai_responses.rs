//! The OpenAI Responses API (`POST {base_url}/responses`).
//!
//! Requests and responses already use Kiteframe's transcript format, so this
//! module forwards items unchanged and only checks the ones Kiteframe acts on.
//! One exception is an input item without `type`, such as frame bindings,
//! which goes out as a user message holding the item's JSON. Another is a
//! `function_call_output` whose `output` is not a string, which goes out as
//! the output's JSON text. The last is tool names: OpenAI accepts only names
//! matching `^[a-zA-Z0-9_-]{1,64}$`, so function tools and calls go out under
//! provider names and calls in the reply come back under the Kiteframe name.

use std::{collections::BTreeSet, time::Duration};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::{
    ApiKey, ModelClient, ModelError, ModelRequest, ModelResponse, connection::Connection,
    tool_names::ToolNames, tool_output::tool_output_text,
};

/// The longest function name OpenAI accepts.
const MAX_TOOL_NAME_CHARS: usize = 64;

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

    fn request_body(&self, mut request: ModelRequest) -> Result<(Value, ToolNames), ModelError> {
        let mut names = ToolNames::new("OpenAI Responses", MAX_TOOL_NAME_CHARS);
        for tool in &mut request.tools {
            rename(tool, "function", &mut names)?;
        }
        for item in &mut request.input {
            // An item without `type` is Kiteframe structured context, such as
            // frame bindings. Responses rejects it as an invalid item, so it
            // goes out as user text holding its JSON, as Anthropic Messages
            // sends it.
            if item
                .as_object()
                .is_some_and(|object| !object.contains_key("type"))
            {
                *item = json!({
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": item.to_string()}],
                });
            }
            rename(item, "function_call", &mut names)?;
            stringify_output(item);
        }
        let body = json!({
            "model": self.connection.model,
            "instructions": request.instructions,
            "input": request.input,
            "tools": request.tools,
            "tool_choice": "auto",
            "store": false,
        });
        Ok((body, names))
    }

    fn parse_response(
        &self,
        response: Value,
        names: &ToolNames,
    ) -> Result<ModelResponse, ModelError> {
        // Only a finished success may be acted on. `failed`, `cancelled`,
        // `queued`, and `in_progress` replies can still carry output items,
        // including a completion call, so any status but `completed` fails.
        if response.get("error").is_some_and(|error| !error.is_null()) {
            return Err(ModelError::Protocol(
                "provider reported an error".to_owned(),
            ));
        }
        match response.get("status").and_then(Value::as_str) {
            Some("completed") => {}
            Some("incomplete") => {
                return Err(ModelError::Protocol("response is incomplete".to_owned()));
            }
            Some(other) => {
                return Err(ModelError::Protocol(format!(
                    "response status {other} is not completed"
                )));
            }
            None => {
                return Err(ModelError::Protocol("missing string status".to_owned()));
            }
        }
        let output = response
            .get("output")
            .and_then(Value::as_array)
            .ok_or_else(|| ModelError::Protocol("missing array output".to_owned()))?;
        if output.is_empty() {
            return Err(ModelError::Protocol("output must not be empty".to_owned()));
        }

        let mut call_ids = BTreeSet::new();
        let mut items = Vec::with_capacity(output.len());
        for item in output {
            validate_known_item(item, &mut call_ids)?;
            let mut item = item.clone();
            if item.get("type").and_then(Value::as_str) == Some("function_call")
                && let Some(Value::String(name)) = item.get_mut("name")
            {
                *name = names.kiteframe(name).to_owned();
            }
            self.connection.check_item_size(&item)?;
            items.push(item);
        }
        Ok(ModelResponse { items })
    }
}

#[async_trait]
impl ModelClient for ResponsesClient {
    async fn respond(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
        let (body, names) = self.request_body(request)?;
        let response = self
            .connection
            .send_json(
                self.client
                    .post(self.connection.endpoint("responses")?)
                    .bearer_auth(self.connection.api_key.expose())
                    .json(&body),
            )
            .await?;
        self.parse_response(response, &names)
    }
}

/// Replaces the name of `value` with its provider name when `value` is an
/// object of type `kind`. Other items, and items without a string name, are
/// forwarded unchanged.
fn rename(value: &mut Value, kind: &str, names: &mut ToolNames) -> Result<(), ModelError> {
    if value.get("type").and_then(Value::as_str) != Some(kind) {
        return Ok(());
    }
    if let Some(Value::String(name)) = value.get_mut("name") {
        *name = names.provider(name)?;
    }
    Ok(())
}

/// Replaces a non-string `output` of a `function_call_output` with its JSON
/// text, because Responses accepts only a string there and Kiteframe stores a
/// tool's result or error as any JSON value. A missing output is forwarded
/// unchanged for the provider to reject.
fn stringify_output(item: &mut Value) {
    if item.get("type").and_then(Value::as_str) != Some("function_call_output") {
        return;
    }
    if let Some(output) = item.get_mut("output")
        && !output.is_string()
    {
        *output = Value::String(tool_output_text(output));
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
    if item
        .get("status")
        .is_some_and(|status| status.as_str() != Some("completed"))
    {
        return Err(ModelError::Protocol(
            "function_call status is not completed".to_owned(),
        ));
    }
    let call_id = required_string(item, "call_id")?;
    required_string(item, "name")?;
    let arguments = required_string(item, "arguments")?;
    // Anthropic Messages accepts only object tool input, so other arguments
    // would leave a transcript that cannot be replayed after a provider switch.
    if !serde_json::from_str::<Value>(arguments).is_ok_and(|arguments| arguments.is_object()) {
        return Err(ModelError::Protocol(
            "function_call arguments must be a JSON object".to_owned(),
        ));
    }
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
