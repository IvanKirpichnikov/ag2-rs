use ag2_core::{DeltaSink, Provider, Usage};
use ag2_gemini::GeminiConfig;
use ag2_http::testing::{Server, history, replay};
use serde_json::json;

#[tokio::test]
async fn function_signature_roundtrips_with_generated_id() {
    let server = Server::json(json!({"candidates":[{"content":{"parts":[
        {"thought":true,"text":"hidden"},
        {"functionCall":{"name":"weather","args":{"city":"Rome"}},"thoughtSignature":"opaque"}
    ]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4,"toolUsePromptTokenCount":1,
    "candidatesTokenCount":6,"thoughtsTokenCount":2}}))
    .await;
    let config = GeminiConfig::new("models/mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(format!("{}/v1beta", server.url))
        .top_p(0.8)
        .extra_body(json!({"generationConfig":{"topK":5}}));
    let response = config
        .complete(history(), DeltaSink::default())
        .await
        .unwrap();
    let request = server.finish().await;
    assert!(
        request
            .headers
            .starts_with("POST /v1beta/models/mock:generateContent ")
    );
    assert!(request.headers.contains("x-goog-api-key: abc"));
    let body = request.body;
    assert_eq!(body["systemInstruction"]["parts"][0]["text"], "Be brief");
    assert_eq!(body["contents"][1]["role"], "model");
    assert_eq!(
        body["contents"][1]["parts"][0]["functionCall"]["args"],
        json!({"city":"Lima"})
    );
    assert_eq!(
        body["contents"][2]["parts"][0]["functionResponse"],
        json!({"id":"old","name":"weather","response":{"result":"sunny"}})
    );
    let parameters = &body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"];
    assert_eq!(parameters["type"], "object");
    assert!(parameters.get("additionalProperties").is_none());
    let generation = &body["generationConfig"];
    assert_eq!(generation["topK"], 5);
    assert_eq!(generation["topP"], 0.8);
    assert_eq!(generation["maxOutputTokens"], 128);
    assert_eq!(generation["responseMimeType"], "application/json");
    assert_eq!(generation["responseJsonSchema"]["type"], "object");
    assert_eq!(response.content, "");
    assert_eq!(
        response.usage,
        Usage {
            input_tokens: 5,
            output_tokens: 8
        }
    );
    let id = response.tool_calls[0].id.clone();
    assert!(!id.is_empty());
    let server =
        Server::json(json!({"candidates":[{"content":{"parts":[{"text":"rain"}]}}]})).await;
    let reply = config
        .base_url(&server.url)
        .complete(replay(response), DeltaSink::default())
        .await
        .unwrap();
    let body = server.finish().await.body;
    let part = &body["contents"][1]["parts"][0];
    assert_eq!(part["thoughtSignature"], "opaque");
    assert_eq!(part["functionCall"]["id"], id);
    assert_eq!(
        body["contents"][2]["parts"][0]["functionResponse"]["id"],
        id
    );
    assert_eq!(reply.content, "rain");
}

#[tokio::test]
async fn streaming_text_and_function_call_with_usage() {
    let server = Server::stream(r#"data: {"candidates":[{"content":{"parts":[{"text":"Hi"}]}}]}

"#,r#"data: {"candidates":[{"content":{"parts":[{"text":" 👋"},{"functionCall":{"id":"a","name":"weather","args":{}}}]},"finishReason":"STOP"}]}

data: {"usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":8}}

"#).await;
    let config = GeminiConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url)
        .streaming(true);
    let (request, response) = server.incremental(config).await;
    assert!(
        request
            .headers
            .starts_with("POST /models/mock:streamGenerateContent?alt=sse ")
    );
    assert_eq!(response.tool_calls[0].id, "a");
    assert_eq!(response.usage.total(), 12);
}

#[tokio::test]
async fn blocked_prompt_returns_provider_error() {
    let server = Server::json(json!({"promptFeedback":{"blockReason":"SAFETY"}})).await;
    let config = GeminiConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url);
    let error = config
        .complete(history(), DeltaSink::default())
        .await
        .unwrap_err();
    server.finish().await;
    assert!(error.to_string().contains("blocked"));
}
#[tokio::test]
async fn user_and_function_media_are_distinct_from_text_parts() {
    use ag2_core::{Input, Message, ModelRequest, Role};
    let server = Server::json(json!({"candidates":[{"content":{"parts":[{"text":"ok"}]}}]})).await;
    let msg = Message::from_parts(
        Role::User,
        vec![
            Input::video(b"abc", "video/mp4"),
            Input::image_url("https://example.com/x.jpg?raw=true"),
            Input::file_id("files/abc", None),
        ],
    );
    let mut result = Message::from_parts(
        Role::Tool,
        vec![Input::text("ok"), Input::image(b"pic", "image/png")],
    );
    result.tool_call_id = Some("id".into());
    result.name = Some("map".into());
    let request = ModelRequest {
        messages: vec![msg, result],
        ..Default::default()
    };
    GeminiConfig::new("mock")
        .http_client(Server::client())
        .base_url(&server.url)
        .api_key("key")
        .complete(request, DeltaSink::default())
        .await
        .unwrap();
    let contents = &server.finish().await.body["contents"];
    let parts = &contents[0]["parts"];
    assert_eq!(
        parts[0]["inlineData"],
        json!({"data":"YWJj","mimeType":"video/mp4"})
    );
    assert_eq!(parts[1]["fileData"]["mimeType"], "image/jpeg");
    assert_eq!(
        parts[2]["fileData"]["fileUri"],
        "https://generativelanguage.googleapis.com/v1beta/files/abc"
    );
    let reply = &contents[1]["parts"][0]["functionResponse"];
    assert_eq!(reply["response"]["result"], "ok");
    assert_eq!(reply["parts"][0]["inlineData"]["data"], "cGlj");
}
