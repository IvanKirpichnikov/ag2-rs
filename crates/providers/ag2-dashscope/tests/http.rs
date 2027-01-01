use ag2_core::{DeltaSink, Provider};
use ag2_dashscope::DashScopeConfig;
use ag2_http::testing::{Server, history};
use serde_json::json;

#[tokio::test]
async fn native_multimodal_request_with_tools_and_response_schema() {
    let server=Server::json(json!({
        "request_id":"r1","output":{"choices":[{"message":{
            "content":[{"text":"weather"}],"tool_calls":[{"id":"abc","function":{"name":"weather","arguments":"{}"}}]
        },"finish_reason":"tool_calls"}]},"usage":{"input_tokens":12,"output_tokens":9}
    })).await;
    let config = DashScopeConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url)
        .temperature(0.25);
    let mut req = history();
    req.messages[1].parts = vec![
        ag2_core::Input::text("Read"),
        ag2_core::Input::image([255], "image/jpeg"),
    ];
    let result = config.complete(req, DeltaSink::default()).await.unwrap();
    let request = server.finish().await;
    assert!(
        request
            .headers
            .starts_with("POST /services/aigc/multimodal-generation/generation ")
    );
    assert!(!request.headers.contains("x-dashscope-sse"));
    let messages = &request.body["input"]["messages"];
    assert_eq!(
        messages[1]["content"],
        json!([{"text":"Read"},{"image":"data:image/jpeg;base64,/w=="}])
    );
    assert_eq!(
        messages[2]["tool_calls"][0]["id"],
        messages[3]["tool_call_id"]
    );
    let options = &request.body["parameters"];
    assert_eq!(options["temperature"], 0.25);
    assert_eq!(options["max_tokens"], 128);
    assert_eq!(options["response_format"]["type"], "json_schema");
    assert_eq!(options["tools"][0]["function"]["name"], "weather");
    assert_eq!(result.tool_calls[0].name, "weather");
    assert_eq!(result.metadata["response_id"], "r1");
    assert_eq!(result.content, "weather");
    assert_eq!(result.usage.total(), 21);
}

#[tokio::test]
async fn truncated_stream_with_string_null_is_rejected() {
    let server=Server::stream("data: {\"output\":{\"choices\":[{\"message\":{\"content\":\"partial\"},\"finish_reason\":\"null\"}]}}\n\n","").await;
    let config = DashScopeConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url)
        .streaming(true);
    let error = config
        .complete(history(), DeltaSink::default())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("incomplete"));
    server.finish().await;
}

#[tokio::test]
async fn stream_yields_before_eof_and_merges_events() {
    let server=Server::stream(r#"data: {"output":{"choices":[{"message":{"content":[{"text":"Hi"}]},"finish_reason":"null"}]}}

"#,r#"data: {"output":{"choices":[{"message":{"content":[{"text":" 👋"}]},"finish_reason":"stop"}]},"usage":{"input_tokens":2,"output_tokens":3}}

"#).await;
    let config = DashScopeConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url)
        .streaming(true);
    let (request, result) = server.incremental(config).await;
    assert_eq!(result.metadata["provider"], "dashscope");
    assert!(request.headers.contains("authorization: Bearer abc"));
    assert!(request.headers.contains("x-dashscope-sse: enable"));
    assert_eq!(request.body["parameters"]["incremental_output"], true);
    assert_eq!(result.usage.total(), 5);
}
