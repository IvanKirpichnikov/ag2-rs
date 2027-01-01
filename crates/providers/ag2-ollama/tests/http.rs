use ag2_core::{DeltaSink, Provider, Usage};
use ag2_http::testing::{Server, history};
use ag2_ollama::OllamaConfig;
use serde_json::json;

#[tokio::test]
async fn chat_replays_object_arguments_and_named_results() {
    let server = Server::json(json!({
        "message":{"content":"calling","tool_calls":[{"function":{"name":"weather","arguments":{"city":"Rome"}}}]},
        "model":"local","done":true,"done_reason":"stop","prompt_eval_count":10,"eval_count":3
    })).await;
    let config = OllamaConfig::new("mock")
        .http_client(Server::client())
        .host(&server.url)
        .api_key("abc")
        .temperature(0.25);
    let response = config
        .complete(history(), DeltaSink::default())
        .await
        .unwrap();
    let request = server.finish().await;
    assert!(request.headers.starts_with("POST /api/chat "));
    assert!(request.headers.contains("authorization: Bearer abc"));
    let body = request.body;
    assert_eq!(body["options"]["num_predict"], 128);
    assert_eq!(body["options"]["temperature"], 0.25);
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(
        body["messages"][2]["tool_calls"][0]["function"]["arguments"],
        json!({"city":"Lima"})
    );
    assert_eq!(body["messages"][3]["tool_name"], "weather");
    assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");
    assert_eq!(body["format"]["type"], "object");
    assert_eq!(body["stream"], false);
    assert_eq!(response.content, "calling");
    assert_eq!(
        response.usage,
        Usage {
            input_tokens: 10,
            output_tokens: 3
        }
    );
    assert_eq!(response.tool_calls[0].arguments, json!({"city":"Rome"}));
    assert!(!response.tool_calls[0].id.is_empty());
    assert_eq!(response.metadata["model"], "local");
}

#[tokio::test]
async fn ndjson_tool_chunks_and_final_metrics() {
    let server = Server::stream("{\"message\":{\"content\":\"Hi\"},\"done\":false}\n",
        r#"{"message":{"content":" 👋","tool_calls":[{"function":{"name":"weather","arguments":{}}}]},"done":false}
{"done":true,"prompt_eval_count":7,"eval_count":5}"#).await;
    let config = OllamaConfig::new("mock")
        .http_client(Server::client())
        .base_url(&server.url)
        .api_key("")
        .streaming(true);
    let (request, response) = server.incremental(config).await;
    assert!(!request.headers.contains("authorization:"));
    assert_eq!(request.body["stream"], true);
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(response.usage.total(), 12);
}

#[tokio::test]
async fn midstream_errors_do_not_return_partial_output() {
    let server = Server::stream(
        "{\"message\":{\"content\":\"partial\"}}\n{\"error\":\"sensitive\"}\n",
        "",
    )
    .await;
    let config = OllamaConfig::new("mock")
        .http_client(Server::client())
        .base_url(&server.url)
        .api_key("")
        .streaming(true);
    let error = config
        .complete(history(), DeltaSink::default())
        .await
        .unwrap_err();
    server.finish().await;
    assert!(!error.to_string().contains("sensitive"));
}
#[tokio::test]
async fn local_images_are_base64_and_remote_media_is_rejected_before_io() {
    use ag2_core::{Error, Input, Message, ModelRequest, Role};
    let server = Server::json(json!({"done":true,"message":{"content":"ok"}})).await;
    let image = Message::from_parts(
        Role::User,
        vec![Input::text("look"), Input::image(b"abc", "image/png")],
    );
    let request = ModelRequest {
        messages: vec![image],
        ..Default::default()
    };
    let model = OllamaConfig::new("mock")
        .http_client(Server::client())
        .base_url(&server.url);
    model.complete(request, DeltaSink::default()).await.unwrap();
    let message = &server.finish().await.body["messages"][0];
    assert_eq!(message["content"], "look");
    assert_eq!(message["images"], json!(["YWJj"]));
    let remote = Message::from_parts(
        Role::User,
        vec![Input::image_url("https://example.com/hidden")],
    );
    let request = ModelRequest {
        messages: vec![remote],
        ..Default::default()
    };
    assert!(matches!(
        model.complete(request, DeltaSink::default()).await,
        Err(Error::Config(_))
    ));
}
