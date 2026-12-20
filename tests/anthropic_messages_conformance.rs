mod support;

use std::time::Duration;

use kiteframe_ai::{
    AnthropicMessagesClient, AnthropicMessagesConfig, ApiKey, ModelErrorKind, ModelRequest,
};
use serde_json::{Value, json};
use support::ModelServer;

#[tokio::test]
async fn client_translates_the_stored_transcript_and_returns_replayable_items() {
    let server = ModelServer::start(json!({
        "type": "message",
        "role": "assistant",
        "content": [
            {"type": "thinking", "thinking": "the user wants tokio", "signature": "sig"},
            {"type": "text", "text": "searching again"},
            {"type": "tool_use", "id": "toolu_3", "name": "docs_search", "input": {"query": "tokio"}}
        ],
        "stop_reason": "tool_use"
    }))
    .await;

    let response = client(&server)
        .respond(ModelRequest {
            instructions: "Complete the task.".to_owned(),
            // Kiteframe stores every tool output after all model output of the frame.
            input: vec![
                json!({"bindings": {"repo": "kiteframe"}}),
                json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "first"}]}),
                json!({"type": "function_call", "call_id": "toolu_1", "name": "docs/search", "arguments": "{\"query\":\"rust\"}"}),
                json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "second"}]}),
                json!({"type": "function_call", "call_id": "toolu_2", "name": "docs/search", "arguments": {"query": "serde"}}),
                json!({"type": "function_call_output", "call_id": "toolu_1", "output": "rust result"}),
                json!({"type": "function_call_output", "call_id": "toolu_2", "output": {"code": "not_found"}}),
            ],
            tools: vec![
                json!({"type": "function", "name": "complete_task", "description": "Complete.", "strict": true, "outcomes": ["done"], "parameters": {"type": "object", "properties": {}}}),
                json!({"type": "function", "name": "docs/search", "description": "", "parameters": {"type": "object", "additionalProperties": false}}),
            ],
        })
        .await
        .expect("model response");

    let request = server.one_request().await;
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/messages");
    assert_eq!(request.header("x-api-key"), Some("test-model-secret"));
    assert_eq!(request.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(request.header("authorization"), None);
    assert_eq!(
        request.body,
        json!({
            "model": "claude-test",
            "max_tokens": 1024,
            "system": "Complete the task.",
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "{\"bindings\":{\"repo\":\"kiteframe\"}}"}]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "first"},
                    {"type": "tool_use", "id": "toolu_1", "name": "docs_search", "input": {"query": "rust"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "rust result"}
                ]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "second"},
                    {"type": "tool_use", "id": "toolu_2", "name": "docs_search", "input": {"query": "serde"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_2", "content": "{\"code\":\"not_found\"}"}
                ]}
            ],
            "tools": [
                {"name": "complete_task", "description": "Complete.", "input_schema": {"type": "object", "properties": {}}},
                {"name": "docs_search", "input_schema": {"type": "object", "additionalProperties": false}}
            ],
            "tool_choice": {"type": "auto"}
        })
    );
    assert_eq!(
        response.items,
        vec![
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "searching again"}]}),
            json!({"type": "function_call", "call_id": "toolu_3", "name": "docs/search", "arguments": "{\"query\":\"tokio\"}"}),
        ]
    );

    // Replaying the returned items reproduces the provider's own assistant turn.
    let replay = ModelServer::start(end_turn()).await;
    let mut input = vec![json!({"type": "message", "role": "user", "content": "go"})];
    input.extend(response.items);
    input.push(json!({"type": "function_call_output", "call_id": "toolu_3", "output": "ok"}));
    client(&replay)
        .respond(ModelRequest {
            instructions: String::new(),
            input,
            tools: Vec::new(),
        })
        .await
        .expect("replayed response");
    assert_eq!(
        replay.one_request().await.body,
        json!({
            "model": "claude-test",
            "max_tokens": 1024,
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "go"}]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "searching again"},
                    {"type": "tool_use", "id": "toolu_3", "name": "docs_search", "input": {"query": "tokio"}}
                ]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_3", "content": "ok"}]}
            ]
        })
    );
}

#[tokio::test]
async fn client_keeps_the_turns_of_messages_without_text() {
    let server = ModelServer::start(json!({
        "content": [
            {"type": "text", "text": ""},
            {"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {}}
        ],
        "stop_reason": "tool_use"
    }))
    .await;
    // A Responses reply can hold a message with no content. Messages rejects
    // empty text blocks but accepts an empty assistant turn.
    let response = client(&server)
        .respond(ModelRequest {
            instructions: String::new(),
            input: vec![
                json!({"type": "message", "role": "user", "content": "a"}),
                json!({"type": "message", "role": "assistant", "content": []}),
                json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "b"}, {"type": "input_text", "text": ""}]}),
                json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": ""}]}),
                json!({"type": "message", "role": "user", "content": "c"}),
            ],
            tools: Vec::new(),
        })
        .await
        .expect("model response");
    assert_eq!(
        server.one_request().await.body["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "a"}]},
            {"role": "assistant", "content": []},
            {"role": "user", "content": [{"type": "text", "text": "b"}]},
            {"role": "assistant", "content": []},
            {"role": "user", "content": [{"type": "text", "text": "c"}]}
        ])
    );
    // The empty text block in the reply is not stored, so it is never replayed.
    assert_eq!(
        response.items,
        vec![
            json!({"type": "function_call", "call_id": "toolu_1", "name": "lookup", "arguments": "{}"})
        ]
    );
}

#[tokio::test]
async fn client_rejects_transcripts_it_cannot_translate_faithfully() {
    for input in [
        vec![json!({"type": "function_call_output", "call_id": "missing", "output": "x"})],
        vec![json!({"type": "reasoning", "summary": []})],
        vec![json!({"type": "message", "role": "developer", "content": "x"})],
        vec![
            json!({"type": "message", "role": "user", "content": [{"type": "input_image", "image_url": "x"}]}),
        ],
        vec![json!({"type": "function_call", "call_id": "c", "name": "t", "arguments": "[1]"})],
    ] {
        let server = ModelServer::start(end_turn()).await;
        let error = client(&server)
            .respond(ModelRequest {
                instructions: "test".to_owned(),
                input,
                tools: Vec::new(),
            })
            .await
            .expect_err("untranslatable input");
        assert_eq!(error.kind(), ModelErrorKind::Protocol);
    }
}

#[tokio::test]
async fn client_rejects_tools_whose_provider_names_collide() {
    let server = ModelServer::start(end_turn()).await;
    let tool =
        |name: &str| json!({"type": "function", "name": name, "parameters": {"type": "object"}});
    let error = client(&server)
        .respond(ModelRequest {
            instructions: "test".to_owned(),
            input: vec![json!({"type": "message", "role": "user", "content": "hi"})],
            tools: vec![tool("docs/search"), tool("docs_search")],
        })
        .await
        .expect_err("colliding tool names");
    assert_eq!(error.kind(), ModelErrorKind::Protocol);
}

#[tokio::test]
async fn client_rejects_incomplete_refused_and_malformed_output() {
    for response in [
        json!({"content": [{"type": "text", "text": "cut"}], "stop_reason": "max_tokens"}),
        json!({"content": [], "stop_reason": "refusal"}),
        json!({"content": [{"type": "text", "text": "x"}]}),
        json!({"content": [], "stop_reason": "end_turn"}),
        json!({"content": [{"type": "text", "text": ""}], "stop_reason": "end_turn"}),
        json!({"content": [{"type": "thinking", "thinking": "x", "signature": "s"}], "stop_reason": "end_turn"}),
        json!({"content": [{"type": "image", "source": {}}], "stop_reason": "end_turn"}),
        json!({"content": [{"type": "tool_use", "id": "t", "name": "tool", "input": "x"}], "stop_reason": "tool_use"}),
        json!({"content": [
            {"type": "tool_use", "id": "t", "name": "tool", "input": {}},
            {"type": "tool_use", "id": "t", "name": "tool", "input": {}}
        ], "stop_reason": "tool_use"}),
        json!({"content": [{"type": "text", "text": "x".repeat(4096)}], "stop_reason": "end_turn"}),
    ] {
        let server = ModelServer::start(response.clone()).await;
        let error = client(&server)
            .respond(user_request())
            .await
            .expect_err(&response.to_string());
        assert_eq!(error.kind(), ModelErrorKind::Protocol, "{response}");
    }
}

#[tokio::test]
async fn client_classifies_provider_statuses() {
    for (status, kind) in [
        (429, ModelErrorKind::RateLimited),
        (529, ModelErrorKind::Unavailable),
        (400, ModelErrorKind::Protocol),
    ] {
        let server = ModelServer::start_with_status(
            status,
            json!({"type": "error", "error": {"type": "x", "message": "x"}}),
        )
        .await;
        let error = client(&server)
            .respond(user_request())
            .await
            .expect_err("provider failure");
        assert_eq!(error.kind(), kind, "status {status}");
    }
}

#[test]
fn client_rejects_unsafe_or_unbounded_configuration() {
    for (base_url, max_tokens) in [
        ("https://key@provider/v1", 1),
        ("https://provider/", 1),
        ("https://provider/v1", 0),
    ] {
        let result = AnthropicMessagesClient::new(AnthropicMessagesConfig::new(
            base_url,
            ApiKey::new("secret"),
            "claude-test",
            max_tokens,
            Duration::from_secs(1),
            1,
        ));
        assert_eq!(
            result.expect_err("configuration must be rejected").kind(),
            ModelErrorKind::Configuration
        );
    }
}

/// Calls the real API with a tool round trip. Run it with
/// `KITEFRAME_ANTHROPIC_API_KEY` set:
/// `cargo test --test anthropic_messages_conformance live_ -- --ignored`
#[tokio::test]
#[ignore = "calls the real Anthropic API"]
async fn live_api_completes_a_tool_round_trip() {
    let key =
        std::env::var("KITEFRAME_ANTHROPIC_API_KEY").expect("set KITEFRAME_ANTHROPIC_API_KEY");
    let client = AnthropicMessagesClient::new(AnthropicMessagesConfig::new(
        "https://api.anthropic.com/v1",
        ApiKey::new(key),
        "claude-haiku-5-5",
        1024,
        Duration::from_secs(60),
        1024 * 1024,
    ))
    .expect("valid configuration");
    let tools = vec![json!({
        "type": "function",
        "name": "codes/lookup_code",
        "description": "Returns the secret code for a name.",
        "parameters": {"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"], "additionalProperties": false},
    })];
    let mut input = vec![
        json!({"bindings": {"name": "kite"}}),
        json!({"type": "message", "role": "user", "content": "Look up the code for the bound name with lookup_code, then reply with only the code."}),
    ];

    let first = client
        .respond(ModelRequest {
            instructions: "Use the tool before answering.".to_owned(),
            input: input.clone(),
            tools: tools.clone(),
        })
        .await
        .expect("first turn");
    let call = first
        .items
        .iter()
        .find(|item| item["type"] == "function_call")
        .expect("the model calls the tool");
    assert_eq!(call["name"], "codes/lookup_code");
    let call_id = call["call_id"].clone();
    input.extend(first.items);
    input.push(json!({"type": "function_call_output", "call_id": call_id, "output": "ZEBRA-42"}));

    let second = client
        .respond(ModelRequest {
            instructions: "Use the tool before answering.".to_owned(),
            input,
            tools,
        })
        .await
        .expect("second turn");
    let reply = second
        .items
        .iter()
        .filter(|item| item["type"] == "message")
        .flat_map(|item| item["content"].as_array().into_iter().flatten())
        .filter_map(|part| part["text"].as_str())
        .collect::<String>();
    assert!(reply.contains("ZEBRA-42"), "unexpected reply: {reply}");
}

fn client(server: &ModelServer) -> AnthropicMessagesClient {
    AnthropicMessagesClient::new(AnthropicMessagesConfig::new(
        server.base_url(),
        ApiKey::new("test-model-secret"),
        "claude-test",
        1024,
        Duration::from_secs(2),
        4096,
    ))
    .expect("valid configuration")
}

fn user_request() -> ModelRequest {
    ModelRequest {
        instructions: "test".to_owned(),
        input: vec![json!({"type": "message", "role": "user", "content": "hi"})],
        tools: Vec::new(),
    }
}

fn end_turn() -> Value {
    json!({"content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"})
}
