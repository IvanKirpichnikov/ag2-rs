use ag2_core::{DeltaSink, Provider};
use ag2_http::testing::{Server, history};
use ag2_zai::ZAIConfig;
use serde_json::json;

#[tokio::test]
async fn schema_instructions_preserve_prompt_and_options() {
    let server = Server::json(json!({
        "choices":[{"message":{"content":"{}","reasoning_content":"hidden"},"finish_reason":"stop"}]
    }))
    .await;
    let config = ZAIConfig::new("mock")
        .http_client(Server::client())
        .api_key("zai")
        .base_url(&server.url)
        .thinking(false)
        .tool_stream(true)
        .extra_body(json!({"user_id":"42"}));
    let result = config
        .complete(history(), DeltaSink::default())
        .await
        .unwrap();
    let body = server.finish().await.body;
    assert_eq!(body["response_format"], json!({"type":"json_object"}));
    let system = body["messages"][0]["content"].as_str().unwrap();
    assert!(system.starts_with("Be brief\n"));
    assert!(system.contains("forecast") && system.contains("additionalProperties"));
    assert_eq!(body["messages"][1]["content"], "Weather?");
    assert_eq!(body["thinking"]["type"], "disabled");
    assert_eq!(body["tool_stream"], true);
    assert_eq!(body["user_id"], "42");
    assert_eq!(result.content, "{}");
}
#[tokio::test]
async fn unsupported_media_is_rejected_locally() {
    let mut req = history();
    req.messages[1].parts = vec![ag2_core::Input::image([255], "image/jpeg")];
    let error = ZAIConfig::new("mock")
        .api_key("abc")
        .base_url("invalid")
        .complete(req, DeltaSink::default())
        .await
        .unwrap_err();
    assert!(matches!(error, ag2_core::Error::Config(_)));
}

#[tokio::test]
async fn stream_yields_before_eof_and_merges_events() {
    let server=Server::stream(r#"data: {"choices":[{"delta":{"content":"Hi","tool_calls":[{"index":"1","id":"next","function":{"name":"moon","arguments":"{}"}},{"index":"0","id":"first","function":{"name":"sun","arguments":"{"}}]}}]}

"#,r#"data: {"choices":[{"delta":{"content":" 👋","tool_calls":[{"index":"0","function":{"arguments":"\"n\":8}"}}]},"finish_reason":"tool_calls"}]}

data: [DONE]

"#).await;
    let config = ZAIConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url)
        .streaming(true);
    let (request, result) = server.incremental(config).await;
    assert_eq!(result.metadata["provider"], "zai");
    assert!(request.headers.contains("authorization: Bearer abc"));
    assert_eq!(result.tool_calls[0].arguments, json!({"n":8}));
    assert_eq!(result.tool_calls[1].name, "moon");
}
