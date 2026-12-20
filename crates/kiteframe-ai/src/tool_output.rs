use serde_json::Value;

/// The text a provider receives for the `output` of a `function_call_output`.
///
/// Kiteframe stores a tool's result or error as any JSON value, while both
/// Responses `function_call_output.output` and Messages `tool_result.content`
/// take text: a provider rejects an object output and the whole turn fails.
/// A string is sent as is; any other value is sent as its compact JSON, so a
/// transcript reads the same to the model under either API.
pub(crate) fn tool_output_text(output: &Value) -> String {
    match output {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}
