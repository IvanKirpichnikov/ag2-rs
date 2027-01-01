use ag2_core::{DeltaSink, Provider};
use ag2_http::testing::{Server, history};
use ag2_mistral::MistralConfig;
use serde_json::json;

#[tokio::test]
async fn multipart_tool_results_documents_and_object_arguments() {
    use ag2_core::{BinaryType, Input};
    let server=Server::json(json!({
        "id":"completion","model":"resolved","choices":[{"message":{
            "content":[{"type":"text","text":"weather"},{"type":"thinking","thinking":[{"text":"private"}]}],
            "tool_calls":[{"id":"a12fg345b","function":{"name":"weather","arguments":{"city":"Rome"}}}]
        },"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":12,"completion_tokens":9}
    })).await;
    let config = MistralConfig::new("mock")
        .http_client(Server::client())
        .api_key("mistral")
        .base_url(&server.url);
    let mut req = history();
    req.messages[1].parts = vec![
        Input::text("Read"),
        Input::url(BinaryType::Document, "https://example.com/doc.pdf"),
        Input::file_id("ref", None),
    ];
    req.messages[3].parts = vec![Input::image([1, 2], "image/png")];
    let result = config.complete(req, DeltaSink::default()).await.unwrap();
    let request = server.finish().await;
    assert!(request.headers.starts_with("POST /chat/completions "));
    let messages = &request.body["messages"];
    assert_eq!(
        messages[1]["content"][1]["document_url"],
        "https://example.com/doc.pdf"
    );
    assert_eq!(
        messages[1]["content"][2],
        json!({"type":"file","file_id":"ref"})
    );
    assert_eq!(
        messages[3]["content"][0]["image_url"],
        "data:image/png;base64,AQI="
    );
    assert_eq!(request.body["max_tokens"], 128);
    assert_eq!(
        request.body["response_format"]["json_schema"]["strict"],
        true
    );
    assert_eq!(result.tool_calls[0].arguments, json!({"city":"Rome"}));
    assert_eq!(result.content, "weather");
    assert_eq!(result.usage.total(), 21);
}

#[tokio::test]
async fn stream_yields_before_eof_and_merges_events() {
    let server=Server::stream(r#"data: {"choices":[{"delta":{"content":[{"type":"text","text":"Hi"}]}}]}

"#,r#"data: {"choices":[{"delta":{"content":" 👋"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":3}}

data: [DONE]

"#).await;
    let config = MistralConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url)
        .streaming(true);
    let (request, result) = server.incremental(config).await;
    assert_eq!(result.metadata["provider"], "mistral");
    assert!(request.headers.contains("authorization: Bearer abc"));
    assert_eq!(result.usage.total(), 5);
}
