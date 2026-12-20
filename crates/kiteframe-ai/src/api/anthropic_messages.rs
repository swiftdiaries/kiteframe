//! The Anthropic Messages API (`POST {base_url}/messages`).
//!
//! Translates Kiteframe's Responses-shaped transcript into Messages turns and
//! the reply back into Responses items, so a stored transcript replays the
//! same way under either API:
//!
//! | Responses item                   | Messages content block              |
//! |----------------------------------|-------------------------------------|
//! | `message` (user or assistant)    | `text` blocks in a turn of that role |
//! | `function_call`                  | assistant `tool_use`                |
//! | `function_call_output`           | user `tool_result`                  |
//! | item without `type`              | user `text` holding the item's JSON |
//!
//! Messages rejects empty text blocks, so empty text is dropped in both
//! directions; a message left without text still keeps its own turn.
//!
//! Anything else, such as a `reasoning` item from another provider, is
//! rejected rather than dropped, so the model never sees a silently shortened
//! transcript.
//!
//! Messages accepts only tool names matching `^[a-zA-Z0-9_-]{1,128}$`, while
//! Kiteframe qualifies MCP tools as `{alias}/{tool}`. Each request therefore
//! sends a provider name for every tool and call, and translates tool calls in
//! the reply back to the Kiteframe name.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use crate::{
    ApiKey, ModelClient, ModelError, ModelRequest, ModelResponse, connection::Connection,
    tool_names::ToolNames,
};

/// The Messages API version this module speaks.
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Deployment-owned connection settings for the Anthropic Messages API.
#[derive(Clone, Debug)]
pub struct AnthropicMessagesConfig {
    connection: Connection,
    max_tokens: u32,
}

impl AnthropicMessagesConfig {
    /// `max_tokens` caps each reply; Messages requires it on every request.
    pub fn new(
        base_url: impl AsRef<str>,
        api_key: ApiKey,
        model: impl Into<String>,
        max_tokens: u32,
        timeout: Duration,
        max_response_item_bytes: usize,
    ) -> Self {
        Self {
            connection: Connection::new(base_url, api_key, model, timeout, max_response_item_bytes),
            max_tokens,
        }
    }
}

#[derive(Debug)]
pub struct AnthropicMessagesClient {
    connection: Connection,
    max_tokens: u32,
    client: reqwest::Client,
}

impl AnthropicMessagesClient {
    pub fn new(config: AnthropicMessagesConfig) -> Result<Self, ModelError> {
        let client = config.connection.http_client()?;
        if config.max_tokens == 0 {
            return Err(ModelError::Configuration(
                "max_tokens must be positive".to_owned(),
            ));
        }
        Ok(Self {
            connection: config.connection,
            max_tokens: config.max_tokens,
            client,
        })
    }

    pub async fn respond(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
        <Self as ModelClient>::respond(self, request).await
    }

    fn request_body(&self, request: &ModelRequest) -> Result<(Value, ToolNames), ModelError> {
        let mut names = ToolNames::new("Anthropic Messages", MAX_TOOL_NAME_CHARS);
        let mut body = Map::new();
        body.insert("model".to_owned(), json!(self.connection.model));
        body.insert("max_tokens".to_owned(), json!(self.max_tokens));
        // Messages rejects an empty system prompt, so an empty one is omitted.
        if !request.instructions.is_empty() {
            body.insert("system".to_owned(), json!(request.instructions));
        }
        body.insert(
            "messages".to_owned(),
            Value::Array(messages(&request.input, &mut names)?),
        );
        // Messages rejects tool_choice without tools.
        if !request.tools.is_empty() {
            let tools = request
                .tools
                .iter()
                .map(|definition| tool(definition, &mut names))
                .collect::<Result<Vec<_>, _>>()?;
            body.insert("tools".to_owned(), Value::Array(tools));
            body.insert("tool_choice".to_owned(), json!({"type": "auto"}));
        }
        Ok((Value::Object(body), names))
    }

    fn parse_response(
        &self,
        response: &Value,
        names: &ToolNames,
    ) -> Result<ModelResponse, ModelError> {
        match response.get("stop_reason").and_then(Value::as_str) {
            Some("end_turn" | "tool_use" | "stop_sequence") => {}
            Some("max_tokens" | "model_context_window_exceeded") => {
                return Err(ModelError::Protocol("response is incomplete".to_owned()));
            }
            Some("refusal") => {
                return Err(ModelError::Protocol(
                    "provider refused the request".to_owned(),
                ));
            }
            Some(other) => {
                return Err(ModelError::Protocol(format!(
                    "unsupported stop_reason: {other}"
                )));
            }
            None => {
                return Err(ModelError::Protocol(
                    "missing string stop_reason".to_owned(),
                ));
            }
        }
        let content = response
            .get("content")
            .and_then(Value::as_array)
            .ok_or_else(|| ModelError::Protocol("missing array content".to_owned()))?;
        let mut call_ids = BTreeSet::new();
        let items = content
            .iter()
            .filter(|block| match block.get("type").and_then(Value::as_str) {
                // A model can think even when the request does not enable it.
                // Messages needs thinking blocks replayed only when thinking
                // is enabled, which this client never does, so they are dropped.
                Some("thinking" | "redacted_thinking") => false,
                // Messages rejects an empty text block in a request, so
                // keeping one would make the transcript unreplayable.
                Some("text") => block.get("text").and_then(Value::as_str) != Some(""),
                _ => true,
            })
            .map(|block| {
                let item = response_item(block, &mut call_ids, names)?;
                self.connection.check_item_size(&item)?;
                Ok(item)
            })
            .collect::<Result<Vec<_>, ModelError>>()?;
        if items.is_empty() {
            return Err(ModelError::Protocol(
                "content must contain text or a tool call".to_owned(),
            ));
        }
        Ok(ModelResponse { items })
    }
}

#[async_trait]
impl ModelClient for AnthropicMessagesClient {
    async fn respond(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
        let (body, names) = self.request_body(&request)?;
        let response = self
            .connection
            .send_json(
                self.client
                    .post(self.connection.endpoint("messages")?)
                    .header("x-api-key", self.connection.api_key.expose())
                    .header("anthropic-version", ANTHROPIC_VERSION)
                    .json(&body),
            )
            .await?;
        self.parse_response(&response, &names)
    }
}

/// The longest tool name Messages accepts.
const MAX_TOOL_NAME_CHARS: usize = 128;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Role {
    User,
    Assistant,
}

impl Role {
    const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

/// Messages turns under construction. Consecutive blocks of one role share a turn.
#[derive(Default)]
struct Turns(Vec<(Role, Vec<Value>)>);

impl Turns {
    /// Starts a turn of `role` unless the last turn has that role, so a
    /// message without text still separates the turns around it instead of
    /// merging them. Messages accepts an empty assistant turn and rejects an
    /// empty user turn, which leaves the request to fail at the provider.
    fn open(&mut self, role: Role) {
        if self.0.last().map(|(last, _)| *last) != Some(role) {
            self.0.push((role, Vec::new()));
        }
    }

    fn push(&mut self, role: Role, block: Value) {
        match self.0.last_mut() {
            Some((last, blocks)) if *last == role => blocks.push(block),
            _ => self.0.push((role, vec![block])),
        }
    }

    fn into_messages(self) -> Vec<Value> {
        self.0
            .into_iter()
            .map(|(role, content)| json!({"role": role.as_str(), "content": content}))
            .collect()
    }
}

/// Builds Messages turns from Responses items.
///
/// Kiteframe stores tool outputs after all model output of a frame, but
/// Messages requires each `tool_result` in the user turn right after its
/// `tool_use`. Outputs are therefore matched by call id and placed after the
/// assistant turn that made the call. An output whose call is absent is an
/// error; a call without an output is sent as is and left to the provider.
fn messages(input: &[Value], names: &mut ToolNames) -> Result<Vec<Value>, ModelError> {
    let mut outputs = BTreeMap::new();
    for item in input {
        if item_type(item)? == Some("function_call_output") {
            let call_id = required_str(item, "call_id", "function_call_output")?;
            let output = item.get("output").ok_or_else(|| {
                ModelError::Protocol("function_call_output is missing output".to_owned())
            })?;
            if outputs.insert(call_id, output).is_some() {
                return Err(ModelError::Protocol(format!(
                    "duplicate function_call_output for call id: {call_id}"
                )));
            }
        }
    }

    let mut turns = Turns::default();
    let mut pending = Vec::new();
    for item in input {
        match item_type(item)? {
            Some("function_call") => {
                let (call_id, block) = tool_use(item, names)?;
                turns.push(Role::Assistant, block);
                pending.push(call_id);
            }
            Some("function_call_output") => {}
            Some("message") => {
                place_tool_results(&mut turns, &mut pending, &mut outputs);
                let (role, blocks) = message(item)?;
                turns.open(role);
                for block in blocks {
                    turns.push(role, block);
                }
            }
            None => {
                place_tool_results(&mut turns, &mut pending, &mut outputs);
                turns.push(Role::User, text_block(item.to_string()));
            }
            Some(other) => {
                return Err(ModelError::Protocol(format!(
                    "input item type {other} cannot be sent to Anthropic Messages"
                )));
            }
        }
    }
    place_tool_results(&mut turns, &mut pending, &mut outputs);
    if let Some(call_id) = outputs.keys().next() {
        return Err(ModelError::Protocol(format!(
            "function_call_output has no preceding function_call: {call_id}"
        )));
    }
    Ok(turns.into_messages())
}

fn place_tool_results<'a>(
    turns: &mut Turns,
    pending: &mut Vec<&'a str>,
    outputs: &mut BTreeMap<&'a str, &Value>,
) {
    for call_id in pending.drain(..) {
        if let Some(output) = outputs.remove(call_id) {
            let content = match output {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            turns.push(
                Role::User,
                json!({"type": "tool_result", "tool_use_id": call_id, "content": content}),
            );
        }
    }
}

fn item_type(item: &Value) -> Result<Option<&str>, ModelError> {
    let Some(object) = item.as_object() else {
        return Err(ModelError::Protocol(
            "input item must be an object".to_owned(),
        ));
    };
    match object.get("type") {
        None => Ok(None),
        Some(Value::String(kind)) => Ok(Some(kind)),
        Some(_) => Err(ModelError::Protocol(
            "input item type must be a string".to_owned(),
        )),
    }
}

fn message(item: &Value) -> Result<(Role, Vec<Value>), ModelError> {
    let role = match item.get("role").and_then(Value::as_str) {
        Some("user") => Role::User,
        Some("assistant") => Role::Assistant,
        Some(other) => {
            return Err(ModelError::Protocol(format!(
                "message role {other} cannot be sent to Anthropic Messages"
            )));
        }
        None => {
            return Err(ModelError::Protocol(
                "message is missing string role".to_owned(),
            ));
        }
    };
    let mut blocks: Vec<Value> = match item.get("content") {
        Some(Value::String(text)) => vec![text_block(text.clone())],
        Some(Value::Array(parts)) => parts
            .iter()
            .map(|part| match part.get("type").and_then(Value::as_str) {
                Some("input_text" | "output_text" | "text") => part
                    .get("text")
                    .and_then(Value::as_str)
                    .map(|text| text_block(text.to_owned()))
                    .ok_or_else(|| {
                        ModelError::Protocol("text content part is missing string text".to_owned())
                    }),
                other => Err(ModelError::Protocol(format!(
                    "message content part {} cannot be sent to Anthropic Messages",
                    other.unwrap_or("without type")
                ))),
            })
            .collect::<Result<_, _>>()?,
        _ => {
            return Err(ModelError::Protocol(
                "message content must be a string or an array".to_owned(),
            ));
        }
    };
    // Messages rejects empty text blocks; they carry nothing for the model.
    blocks.retain(|block| block["text"] != "");
    Ok((role, blocks))
}

fn tool_use<'a>(item: &'a Value, names: &mut ToolNames) -> Result<(&'a str, Value), ModelError> {
    let call_id = required_str(item, "call_id", "function_call")?;
    let name = names.provider(required_str(item, "name", "function_call")?)?;
    // Responses encodes arguments as a JSON string; Kiteframe also accepts an object.
    let input = match item.get("arguments") {
        Some(Value::String(arguments)) => serde_json::from_str(arguments)
            .map_err(|_| ModelError::Protocol("function_call arguments must be JSON".to_owned()))?,
        Some(arguments) => arguments.clone(),
        None => {
            return Err(ModelError::Protocol(
                "function_call is missing arguments".to_owned(),
            ));
        }
    };
    if !input.is_object() {
        return Err(ModelError::Protocol(
            "function_call arguments must be a JSON object".to_owned(),
        ));
    }
    Ok((
        call_id,
        json!({"type": "tool_use", "id": call_id, "name": name, "input": input}),
    ))
}

fn tool(tool: &Value, names: &mut ToolNames) -> Result<Value, ModelError> {
    if tool.get("type").and_then(Value::as_str) != Some("function") {
        return Err(ModelError::Protocol(
            "only function tools can be sent to Anthropic Messages".to_owned(),
        ));
    }
    let name = names.provider(required_str(tool, "name", "tool")?)?;
    let parameters = tool
        .get("parameters")
        .filter(|parameters| parameters.is_object())
        .ok_or_else(|| ModelError::Protocol("tool is missing object parameters".to_owned()))?;
    let mut translated = json!({"name": name, "input_schema": parameters});
    if let Some(description) = tool
        .get("description")
        .and_then(Value::as_str)
        .filter(|description| !description.is_empty())
    {
        translated["description"] = json!(description);
    }
    Ok(translated)
}

fn response_item(
    block: &Value,
    call_ids: &mut BTreeSet<String>,
    names: &ToolNames,
) -> Result<Value, ModelError> {
    match block.get("type").and_then(Value::as_str) {
        Some("text") => {
            let text = block.get("text").and_then(Value::as_str).ok_or_else(|| {
                ModelError::Protocol("text block is missing string text".to_owned())
            })?;
            Ok(json!({
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": text}],
            }))
        }
        Some("tool_use") => {
            let id = required_str(block, "id", "tool_use")?;
            let name = names.kiteframe(required_str(block, "name", "tool_use")?);
            let input = block
                .get("input")
                .filter(|input| input.is_object())
                .ok_or_else(|| {
                    ModelError::Protocol("tool_use is missing object input".to_owned())
                })?;
            if !call_ids.insert(id.to_owned()) {
                return Err(ModelError::Protocol(format!(
                    "duplicate function call id: {id}"
                )));
            }
            Ok(json!({
                "type": "function_call",
                "call_id": id,
                "name": name,
                "arguments": input.to_string(),
            }))
        }
        Some(other) => Err(ModelError::Protocol(format!(
            "unsupported content block type: {other}"
        ))),
        None => Err(ModelError::Protocol(
            "content block is missing string type".to_owned(),
        )),
    }
}

fn required_str<'a>(value: &'a Value, field: &str, owner: &str) -> Result<&'a str, ModelError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| ModelError::Protocol(format!("{owner} is missing string {field}")))
}

fn text_block(text: String) -> Value {
    json!({"type": "text", "text": text})
}
