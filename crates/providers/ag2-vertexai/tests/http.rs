use ag2_core::{DeltaSink, Provider};
use ag2_http::testing::{Server, history};
use ag2_vertexai::VertexAIConfig;
use serde_json::json;

#[tokio::test]
async fn vertex_has_a_scoped_endpoint_and_oauth_header() {
    let server = Server::json(json!({
        "candidates":[{"content":{"parts":[{"text":"ok"},{"inlineData":{"mimeType":"image/png","data":"aW1n"}}]},"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":3}
    }))
    .await;
    let config = VertexAIConfig::new("models/gemini-demo")
        .project("my-project")
        .location("us-central1")
        .token_source(|| async { Ok("test-token".into()) })
        .http_client(Server::client())
        .base_url(format!("{}/v1", server.url));
    let out = config
        .complete(history(), DeltaSink::default())
        .await
        .unwrap();
    assert_eq!(
        out.parts,
        [
            ag2_core::Input::text("ok"),
            ag2_core::Input::image(b"img", "image/png")
        ]
    );
    let req = server.finish().await;
    assert!(req.headers.starts_with("POST /v1/projects/my-project/locations/us-central1/publishers/google/models/gemini-demo:generateContent "));
    assert!(req.headers.contains("authorization: Bearer test-token"));
    assert!(!req.headers.contains("x-goog-api-key"));
    assert_eq!(req.body["generationConfig"]["maxOutputTokens"], 128);
    assert_eq!(
        req.body["contents"][2]["parts"][0]["functionResponse"]["name"],
        "weather"
    );
    assert_eq!(out.content, "ok");
    assert_eq!(out.usage.total(), 15);
    assert_eq!(out.metadata["provider"], "vertexai");
}

#[tokio::test]
async fn streams_incrementally_and_preserves_call_signatures() {
    let server=Server::stream("data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Hi\"}]}}]}\n\n",
    r#"data: {"candidates":[{"content":{"parts":[{"text":" 👋"},{"thoughtSignature":"proof","functionCall":{"id":"a","name":"weather","args":{}}}]},"finishReason":"STOP"}]}

"#).await;
    let config = VertexAIConfig::new("mock")
        .project("sample")
        .location("global")
        .access_token("test")
        .streaming(true)
        .http_client(Server::client())
        .base_url(&server.url);
    let (req, out) = server.incremental(config).await;
    assert!(
        req.headers.contains(
            "locations/global/publishers/google/models/mock:streamGenerateContent?alt=sse"
        )
    );
    assert_eq!(out.metadata["gemini_signatures"]["a"], "proof");
}

#[tokio::test]
async fn invalid_project_never_obtains_a_token() {
    let config = VertexAIConfig::new("mock")
        .project("../invalid")
        .token_source(|| async { panic!("unexpected authentication") });
    assert!(
        config
            .complete(history(), DeltaSink::default())
            .await
            .unwrap_err()
            .to_string()
            .contains("project")
    );
}
