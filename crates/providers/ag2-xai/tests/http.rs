use ag2_core::{DeltaSink, Provider};
use ag2_http::testing::{Server, history};
use ag2_xai::XAIConfig;
use serde_json::json;

#[tokio::test]
async fn chat_replays_tools_with_structured_outputs_and_images() {
    let server = Server::json(json!({
        "id":"completion","model":"resolved","choices":[{"message":{
            "content":"sun","reasoning_content":"private"
        },"finish_reason":"stop"}],"usage":{"prompt_tokens":12,"completion_tokens":9}
    }))
    .await;
    let config = XAIConfig::new("mock")
        .http_client(Server::client())
        .api_key("xai")
        .base_url(format!("{}/v1", server.url));
    let mut req = history();
    req.messages[1].parts = vec![ag2_core::Input::image([255], "image/jpeg")];
    let result = config.complete(req, DeltaSink::default()).await.unwrap();
    let request = server.finish().await;
    assert!(request.headers.starts_with("POST /v1/chat/completions "));
    let messages = &request.body["messages"];
    assert_eq!(
        messages[1]["content"][0]["image_url"]["url"],
        "data:image/jpeg;base64,/w=="
    );
    assert_eq!(
        messages[2]["tool_calls"][0]["id"],
        messages[3]["tool_call_id"]
    );
    assert_eq!(request.body["max_tokens"], 128);
    assert_eq!(
        request.body["response_format"]["json_schema"]["schema"]["required"],
        json!(["forecast"])
    );
    assert_eq!(result.content, "sun");
    assert_eq!(result.usage.total(), 21);
}

#[tokio::test]
async fn stream_yields_before_eof_and_merges_events() {
    let server=Server::stream(r#"data: {"choices":[{"delta":{"reasoning_content":"private"}}]}

data: {"choices":[{"delta":{"content":"Hi"}}]}

"#,r#"data: {"choices":[{"delta":{"content":" 👋","tool_calls":[{"index":0,"id":"call1","function":{"name":"weather","arguments":"{\"city\":"}}]}}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call1","function":{"arguments":"\"Madrid\"}"}}]},"finish_reason":"tool_calls"}]}

data: {"choices":[],"usage":{"prompt_tokens":2,"completion_tokens":3}}

data: [DONE]

"#).await;
    let config = XAIConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url)
        .streaming(true);
    let (request, result) = server.incremental(config).await;
    assert_eq!(result.metadata["provider"], "xai");
    assert!(request.headers.contains("authorization: Bearer abc"));
    assert_eq!(result.tool_calls[0].arguments, json!({"city":"Madrid"}));
    assert_eq!(result.usage.total(), 5);
}
#[tokio::test]
async fn reasoning_is_added_only_when_reported_outside_completion() {
    for usage in [
        json!({"prompt_tokens":7,"completion_tokens":3,"reasoning_tokens":2,"cached_prompt_text_tokens":1}),
        json!({"prompt_tokens":7,"completion_tokens":5,"completion_tokens_details":{"reasoning_tokens":2},"prompt_tokens_details":{"cached_tokens":1}}),
    ] {
        let server =
            Server::json(json!({"choices":[{"message":{"content":"ok"}}],"usage":usage})).await;
        let result = XAIConfig::new("mock")
            .http_client(Server::client())
            .api_key("abc")
            .base_url(&server.url)
            .complete(history(), DeltaSink::default())
            .await
            .unwrap();
        server.finish().await;
        assert_eq!(result.usage.total(), 12);
        assert_eq!(result.counters().thinking_tokens, Some(2));
        assert_eq!(result.counters().cache_read_input_tokens, Some(1));
    }
}
#[tokio::test]
async fn responses_with_file_inputs_reject_conflicting_item_kinds() {
    use ag2_core::{Error, Input};
    let wire = [
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c","name":"weather","arguments":"{}"}}),
        json!({"type":"response.completed","response":{"output":[{"type":"message","content":[]}]}}),
    ].iter().map(|event|format!("data: {event}\n\n")).collect::<String>();
    let server = Server::stream(&wire, "").await;
    let mut request = history();
    request.messages[1].parts = vec![Input::file_id("file-a", None)];
    let result = XAIConfig::new("mock")
        .http_client(Server::client())
        .api_key("local")
        .base_url(&server.url)
        .streaming(true)
        .complete(request, DeltaSink::default())
        .await;
    let request = server.finish().await;
    assert!(request.headers.starts_with("POST /responses "));
    assert!(matches!(result, Err(Error::Provider(_))));
}
