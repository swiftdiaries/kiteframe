mod support;

use std::time::Duration;

use kiteframe_ai::{
    ApiKey, ModelErrorKind, ModelRequest, ModelResponse, ModelResponseItemKind, ResponsesClient,
    ResponsesConfig,
};
use serde_json::{Value, json};
use support::ModelServer;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

#[tokio::test]
async fn client_replays_full_ordered_history_and_preserves_unknown_output_items() {
    let unknown = json!({"type": "provider_extension", "opaque": {"ordinal": 3}});
    let server = ModelServer::start(json!({
        "status": "completed",
        "error": null,
        "output": [
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ready"}]},
            unknown,
            {"type": "function_call", "call_id": "call_2", "name": "docs_search", "arguments": "{}"}
        ]
    }))
    .await;
    let client = ResponsesClient::new(ResponsesConfig::new(
        server.base_url(),
        ApiKey::new("test-model-secret"),
        "test-model",
        Duration::from_secs(2),
        4096,
    ))
    .expect("valid configuration");

    let response = client
        .respond(ModelRequest {
            instructions: "Complete the task.".to_owned(),
            input: vec![
                json!({"bindings": {"repo": "kiteframe"}}),
                json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "first"}]}),
                json!({"type": "function_call", "call_id": "call_1", "name": "docs/search", "arguments": "{\"query\":\"rust\"}"}),
                json!({"type": "function_call_output", "call_id": "call_1", "output": "result"}),
            ],
            tools: vec![json!({"type": "function", "name": "docs/search", "strict": true, "parameters": {"type": "object", "additionalProperties": false}})],
        })
        .await
        .expect("model response");

    let request = server.one_request().await;
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/responses");
    assert_eq!(
        request.body,
        json!({
            "model": "test-model",
            "instructions": "Complete the task.",
            "input": [
                // Responses rejects an untyped item, so bindings go out as user text.
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "{\"bindings\":{\"repo\":\"kiteframe\"}}"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "first"}]},
                {"type": "function_call", "call_id": "call_1", "name": "docs_search", "arguments": "{\"query\":\"rust\"}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "result"}
            ],
            "tools": [{"type": "function", "name": "docs_search", "strict": true, "parameters": {"type": "object", "additionalProperties": false}}],
            "tool_choice": "auto",
            "store": false
        })
    );
    assert_eq!(response.items[1], unknown);
    assert_eq!(
        response.items[2],
        json!({"type": "function_call", "call_id": "call_2", "name": "docs/search", "arguments": "{}"})
    );
    assert_eq!(
        ModelResponse::item_kind(&response.items[0]),
        ModelResponseItemKind::Message
    );
    assert_eq!(
        ModelResponse::item_kind(&response.items[1]),
        ModelResponseItemKind::Unknown
    );
}

#[tokio::test]
async fn client_truncates_long_tool_names_and_rejects_collisions() {
    let tool =
        |name: &str| json!({"type": "function", "name": name, "parameters": {"type": "object"}});
    let long = format!("server/{}", "t".repeat(70));
    let server = ModelServer::start(json!({
        "status": "completed",
        "output": [{"type": "message", "role": "assistant", "content": []}]
    }))
    .await;
    client(&server)
        .respond(ModelRequest {
            instructions: "test".to_owned(),
            input: Vec::new(),
            tools: vec![tool(&long)],
        })
        .await
        .expect("model response");
    assert_eq!(
        server.one_request().await.body["tools"][0]["name"],
        json!(format!("server_{}", "t".repeat(57)))
    );

    for (input, tools) in [
        (Vec::new(), vec![tool("docs/search"), tool("docs_search")]),
        // A tool can collide with a name that only replayed history uses.
        (
            vec![
                json!({"type": "function_call", "call_id": "call_1", "name": "docs/search", "arguments": "{}"}),
            ],
            vec![tool("docs_search")],
        ),
    ] {
        let server = ModelServer::start(json!({"status": "completed", "output": []})).await;
        let error = client(&server)
            .respond(ModelRequest {
                instructions: "test".to_owned(),
                input,
                tools,
            })
            .await
            .expect_err("colliding tool names");
        assert_eq!(error.kind(), ModelErrorKind::Protocol);
    }
}

#[tokio::test]
async fn client_sends_tool_outputs_as_strings() {
    let server = ModelServer::start(json!({
        "status": "completed",
        "output": [{"type": "message", "role": "assistant", "content": []}]
    }))
    .await;
    let call = |call_id: &str| json!({"type": "function_call", "call_id": call_id, "name": "lookup", "arguments": "{}"});
    let output = |call_id: &str, output: Value| json!({"type": "function_call_output", "call_id": call_id, "output": output});
    client(&server)
        .respond(ModelRequest {
            instructions: "test".to_owned(),
            input: vec![
                call("call_1"),
                call("call_2"),
                call("call_3"),
                output("call_1", json!({"code": "not_found", "detail": ["a", 1]})),
                output("call_2", json!("{\"already\":\"text\"}")),
                output("call_3", json!(42)),
            ],
            tools: Vec::new(),
        })
        .await
        .expect("model response");

    // Responses accepts only a string output, so a stored JSON result goes
    // out as its JSON text, as Anthropic Messages sends it, and a string is
    // not encoded a second time.
    let body = server.one_request().await.body;
    assert_eq!(
        body["input"][3]["output"],
        json!("{\"code\":\"not_found\",\"detail\":[\"a\",1]}")
    );
    assert_eq!(body["input"][4]["output"], json!("{\"already\":\"text\"}"));
    assert_eq!(body["input"][5]["output"], json!("42"));
}

#[test]
fn client_rejects_unsafe_or_unbounded_configuration() {
    for base_url in [
        "not a url",
        "ftp://provider/v1",
        "https://key@provider/v1",
        "https://provider/",
    ] {
        let result = ResponsesClient::new(ResponsesConfig::new(
            base_url,
            ApiKey::new("secret"),
            "model",
            Duration::from_secs(1),
            1,
        ));
        assert_eq!(
            result.expect_err("configuration must be rejected").kind(),
            ModelErrorKind::Configuration
        );
    }
    let result = ResponsesClient::new(ResponsesConfig::new(
        "https://provider/v1",
        ApiKey::new("secret"),
        "model",
        Duration::ZERO,
        1,
    ));
    assert_eq!(
        result.expect_err("zero timeout must be rejected").kind(),
        ModelErrorKind::Configuration
    );
    // An empty key would go out as a bare `Bearer`; a line break would fail
    // every request as if the provider were down.
    for api_key in ["", " ", "sk-test\r\nx-injected: 1"] {
        let result = ResponsesClient::new(ResponsesConfig::new(
            "https://provider/v1",
            ApiKey::new(api_key),
            "model",
            Duration::from_secs(1),
            1,
        ));
        let error = result.expect_err("unusable API key must be rejected");
        assert_eq!(error.kind(), ModelErrorKind::Configuration, "{api_key:?}");
        assert!(!error.to_string().contains("sk-test"));
    }
}

#[tokio::test]
async fn client_rejects_unfinished_failed_and_malformed_output() {
    // Each unfinished or failed reply still carries a completion call, which
    // the engine would act on if the client returned it.
    let completion = json!({"type": "function_call", "status": "completed", "call_id": "call_1", "name": "complete_task", "arguments": "{\"outcome\":\"done\",\"fields\":{}}"});
    for response in [
        json!({"status": "incomplete", "output": [completion]}),
        json!({"status": "failed", "error": {"code": "server_error", "message": "x"}, "output": [completion]}),
        json!({"status": "cancelled", "output": [completion]}),
        json!({"status": "queued", "output": [completion]}),
        json!({"status": "in_progress", "output": [completion]}),
        json!({"status": "paused", "output": [completion]}),
        json!({"output": [completion]}),
        json!({"status": "completed", "error": {"code": "server_error", "message": "x"}, "output": [completion]}),
        json!({"status": "completed", "output": [{"type": "function_call", "status": "in_progress", "call_id": "call_1", "name": "complete_task", "arguments": "{}"}]}),
        json!({"status": "completed", "output": ["not an item"]}),
        json!({"status": "completed", "output": [{"type": "function_call", "call_id": "call_1", "name": "tool", "arguments": "not json"}]}),
        // Anthropic Messages accepts only object tool input, so a scalar
        // could not be replayed after a provider switch.
        json!({"status": "completed", "output": [{"type": "function_call", "call_id": "call_1", "name": "tool", "arguments": "5"}]}),
        json!({"status": "completed", "output": [
            {"type": "function_call", "call_id": "call_1", "name": "tool", "arguments": "{}"},
            {"type": "function_call", "call_id": "call_1", "name": "tool", "arguments": "{}"}
        ]}),
    ] {
        let server = ModelServer::start(response.clone()).await;
        let client = client(&server);
        let error = client
            .respond(empty_request())
            .await
            .expect_err(&response.to_string());
        assert_eq!(error.kind(), ModelErrorKind::Protocol, "{response}");
    }
}

#[tokio::test]
async fn client_classifies_rate_limits_and_server_errors_as_transient() {
    let rate_limited = ModelServer::start_with_status(429, json!({"error": "slow down"})).await;
    let error = client(&rate_limited)
        .respond(empty_request())
        .await
        .expect_err("rate limit");
    assert_eq!(error.kind(), ModelErrorKind::RateLimited);

    let unavailable = ModelServer::start_with_status(503, json!({"error": "down"})).await;
    let error = client(&unavailable)
        .respond(empty_request())
        .await
        .expect_err("server failure");
    assert_eq!(error.kind(), ModelErrorKind::Unavailable);

    let timed_out = ModelServer::start_with_status(408, json!({"error": "too slow"})).await;
    let error = client(&timed_out)
        .respond(empty_request())
        .await
        .expect_err("request timeout");
    assert_eq!(error.kind(), ModelErrorKind::Timeout);
}

#[tokio::test]
async fn client_bounds_the_body_and_classifies_body_read_failures() {
    let completed = json!({"status": "completed", "output": [
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]}
    ]});
    let reply = |headers: &str, body: &str| {
        format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n{headers}\r\n{body}")
    };
    let ok = completed.to_string();
    let content_length = |body: &str| format!("content-length: {}\r\n", body.len());
    // Every item fits the 4096-byte item limit, but the body exceeds the
    // 64 KiB body limit.
    let mut padded = completed.clone();
    padded["usage"] = json!("x".repeat(70_000));
    let padded = padded.to_string();

    for (name, server, kind) in [
        (
            "body within the limit",
            raw_server(reply(&content_length(&ok), &ok), Hold::Close).await,
            None,
        ),
        (
            "declared body over the limit",
            raw_server(reply(&content_length(&padded), &padded), Hold::Close).await,
            Some(ModelErrorKind::Protocol),
        ),
        (
            "undeclared body over the limit",
            raw_server(reply("connection: close\r\n", &padded), Hold::Close).await,
            Some(ModelErrorKind::Protocol),
        ),
        (
            "body shorter than its content-length",
            raw_server(reply("content-length: 1000\r\n", &ok), Hold::Close).await,
            Some(ModelErrorKind::Unavailable),
        ),
        (
            "body that stalls past the timeout",
            raw_server(reply("content-length: 1000\r\n", &ok), Hold::Open).await,
            Some(ModelErrorKind::Timeout),
        ),
    ] {
        let client = ResponsesClient::new(ResponsesConfig::new(
            server,
            ApiKey::new("test-model-secret"),
            "test-model",
            Duration::from_millis(500),
            4096,
        ))
        .expect("valid configuration");
        let result = client.respond(empty_request()).await;
        assert_eq!(result.err().map(|error| error.kind()), kind, "{name}");
    }
}

#[derive(Clone, Copy)]
enum Hold {
    Close,
    Open,
}

/// Serves one request with `reply` written as is, then closes the connection
/// or holds it open past any client timeout.
async fn raw_server(reply: String, hold: Hold) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind raw test server");
    let address = listener.local_addr().expect("read local address");
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept test request");
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];
        // The request is complete once its JSON body parses.
        loop {
            let read = stream.read(&mut buffer).await.expect("read test request");
            request.extend_from_slice(&buffer[..read]);
            let body = request
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|end| &request[end + 4..]);
            if read == 0 || body.is_some_and(|body| serde_json::from_slice::<Value>(body).is_ok()) {
                break;
            }
        }
        stream
            .write_all(reply.as_bytes())
            .await
            .expect("write test response");
        if matches!(hold, Hold::Open) {
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    });
    format!("http://{address}/v1")
}

/// Calls OpenRouter's Responses API with a tool round trip. It shows that a
/// real Responses provider's replies pass the status checks; OpenRouter only
/// proxies OpenAI, so it does not prove what OpenAI itself accepts. Run it
/// with `KITEFRAME_OPENROUTER_KEY` set:
/// `cargo test --test responses_conformance live_ -- --ignored`
#[tokio::test]
#[ignore = "calls the real OpenRouter API"]
async fn live_openrouter_completes_a_tool_round_trip() {
    let key = std::env::var("KITEFRAME_OPENROUTER_KEY").expect("set KITEFRAME_OPENROUTER_KEY");
    let client = ResponsesClient::new(ResponsesConfig::new(
        "https://openrouter.ai/api/v1",
        ApiKey::new(key),
        "openai/gpt-5-mini",
        Duration::from_secs(120),
        1024 * 1024,
    ))
    .expect("valid configuration");
    let tools = vec![json!({
        "type": "function",
        "name": "codes/lookup_code",
        "description": "Returns the secret code for a name.",
        "parameters": {"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"], "additionalProperties": false},
    })];
    // The engine sends frame bindings as an untyped first item.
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

fn client(server: &ModelServer) -> ResponsesClient {
    ResponsesClient::new(ResponsesConfig::new(
        server.base_url(),
        ApiKey::new("test-model-secret"),
        "test-model",
        Duration::from_secs(2),
        4096,
    ))
    .expect("valid configuration")
}

fn empty_request() -> ModelRequest {
    ModelRequest {
        instructions: "test".to_owned(),
        input: Vec::new(),
        tools: Vec::new(),
    }
}
