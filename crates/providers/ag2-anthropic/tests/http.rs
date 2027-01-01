use ag2_anthropic::AnthropicConfig;
use ag2_core::{DeltaSink, Input, Provider, Usage};
use ag2_http::testing::{Server, history, replay};
use serde_json::json;

#[tokio::test]
async fn messages_replay_parallel_tool_results_and_signed_thinking() {
    let thinking = json!({"type":"thinking","thinking":"note","signature":"opaque"});
    let server = Server::json(json!({
        "content":[thinking,{"type":"tool_use","id":"new","name":"weather","input":{"city":"Rome"}}],
        "stop_reason":"tool_use","usage":{"input_tokens":2,"cache_read_input_tokens":3,"cache_creation_input_tokens":5,"output_tokens":4,"cache_creation":{"ephemeral_1h_input_tokens":2},"output_tokens_details":{"thinking_tokens":1}}
    })).await;
    let config = AnthropicConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url);
    let mut history = history();
    let mut call = history.messages[2].tool_calls[0].clone();
    call.id = "parallel".into();
    history.messages[2].tool_calls.push(call);
    let mut result = history.messages[3].clone();
    result.tool_call_id = Some("parallel".into());
    history.messages.push(result);
    let response = config
        .complete(history, DeltaSink::default())
        .await
        .unwrap();
    let request = server.finish().await;
    assert!(request.headers.starts_with("POST /v1/messages "));
    assert!(request.headers.contains("x-api-key: abc"));
    assert!(request.headers.contains("anthropic-version: 2023-06-01"));
    let body = request.body;
    assert_eq!(body["system"], "Be brief");
    assert_eq!(body["max_tokens"], 128);
    assert_eq!(
        body["messages"][1]["content"][0],
        json!({"type":"tool_use","id":"old","input":{"city":"Lima"},"name":"weather"})
    );
    assert_eq!(body["messages"][2]["content"][1]["tool_use_id"], "parallel");
    assert_eq!(body["messages"][2]["role"], "user");
    assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
    assert_eq!(
        body["output_config"]["format"]["schema"]["properties"]["forecast"]["items"]["additionalProperties"],
        false
    );
    assert_eq!(
        response.usage,
        Usage {
            input_tokens: 10,
            output_tokens: 4
        }
    );
    assert_eq!(response.metadata["finish_reason"], "tool_use");
    let usage = response.counters();
    assert_eq!(usage.cache_read_input_tokens, Some(3));
    assert_eq!(usage.cache_creation_input_tokens, Some(5));
    assert_eq!(usage.cache_creation_extended_input_tokens, Some(2));
    assert_eq!(usage.thinking_tokens, Some(1));
    assert_eq!(usage.total_tokens, Some(14));
    let server =
        Server::json(json!({"content":[{"type":"text","text":"ra"},{"type":"text","text":"in"}]}))
            .await;
    let reply = config
        .base_url(&server.url)
        .complete(replay(response), DeltaSink::default())
        .await
        .unwrap();
    let body = server.finish().await.body;
    assert_eq!(body["messages"][1]["content"][0], thinking);
    assert_eq!(body["messages"][1]["content"][1]["id"], "new");
    assert_eq!(body["messages"][2]["content"][0]["tool_use_id"], "new");
    assert_eq!(reply.content, "rain");
    assert_eq!(reply.parts, [Input::text("ra"), Input::text("in")]);
}

#[tokio::test]
async fn stream_content_uses_partial_arguments_and_final_usage() {
    let server = Server::stream(r#"data: {"type":"message_start","message":{"usage":{"input_tokens":4,"output_tokens":1}}}

data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}

"#,r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" 👋"}}

data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","name":"weather","id":"call","input":{}}}

data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"city\":"}}

data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"Lima\"}"}}

data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":8}}

data: {"type":"message_stop"}

"#).await;
    let config = AnthropicConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url)
        .streaming(true);
    let (request, response) = server.incremental(config).await;
    assert_eq!(request.body["stream"], true);
    assert_eq!(response.parts, [Input::text("Hi 👋")]);
    assert_eq!(
        response.usage,
        Usage {
            input_tokens: 4,
            output_tokens: 8
        }
    );
    assert_eq!(response.tool_calls[0].arguments, json!({"city":"Lima"}));
}

#[tokio::test]
async fn incomplete_stream_is_an_error() {
    let server = Server::stream("data: {\"type\":\"message_start\"}\n\n", "").await;
    let config = AnthropicConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url)
        .streaming(true);
    let error = config
        .complete(history(), DeltaSink::default())
        .await
        .unwrap_err();
    server.finish().await;
    assert!(error.to_string().contains("incomplete"));
}
#[tokio::test]
async fn image_plain_text_pdf_and_uploaded_file_become_native_content_blocks() {
    use ag2_core::{Input, Message, ModelRequest, Role};
    let server = Server::json(json!({"content":[{"type":"text","text":"yes"}]})).await;
    let msg = Message::from_parts(
        Role::User,
        vec![
            Input::text("read"),
            Input::image(b"img", "image/png"),
            Input::document(b"hello", "text/plain"),
            Input::document(b"pdf", "application/pdf"),
            Input::file_id("pic", Some("map.JPG".into())),
        ],
    );
    let request = ModelRequest {
        messages: vec![msg],
        ..Default::default()
    };
    AnthropicConfig::new("mock")
        .http_client(Server::client())
        .base_url(&server.url)
        .api_key("key")
        .complete(request, DeltaSink::default())
        .await
        .unwrap();
    let parts = &server.finish().await.body["messages"][0]["content"];
    assert_eq!(parts[0]["text"], "read");
    assert_eq!(parts[1]["source"]["data"], "aW1n");
    assert_eq!(parts[2]["source"]["data"], "hello");
    assert_eq!(parts[3]["source"]["type"], "base64");
    assert_eq!(
        parts[4],
        json!({"type":"image","source":{"type":"file","file_id":"pic"}})
    );
}
