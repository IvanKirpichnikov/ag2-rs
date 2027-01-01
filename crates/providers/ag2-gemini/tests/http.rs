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
    "candidatesTokenCount":6,"thoughtsTokenCount":2,"cachedContentTokenCount":0,"totalTokenCount":13}}))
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
    assert_eq!(response.counters().cache_read_input_tokens, Some(0));
    assert_eq!(response.counters().thinking_tokens, Some(2));
    assert_eq!(response.counters().total_tokens, Some(13));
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
#[tokio::test]
async fn typed_inline_and_remote_parts_replay_in_both_modes() {
    use ag2_core::{Event, ModelRequest, Part};
    let raw = json!([{"text":"before"},{"inlineData":{"mimeType":"image/png","data":"aW1n","displayName":"plot.png"},"thoughtSignature":"opaque"},{"text":"after"},{"fileData":{"fileUri":"gs://bucket/voice","mimeType":"audio/wav"}}]);
    let first = json!({"candidates":[{"content":{"parts":raw},"finishReason":"STOP"}]});
    for stream in [false, true] {
        let server = if stream {
            Server::stream(&format!("data: {first}\n\n"), "").await
        } else {
            Server::json(first.clone()).await
        };
        let config = GeminiConfig::new("demo")
            .http_client(Server::client())
            .api_key("abc")
            .base_url(&server.url)
            .streaming(stream);
        let (sink, mut rx) = DeltaSink::parts_channel(8);
        let out = config.clone().complete(history(), sink).await.unwrap();
        server.finish().await;
        assert_eq!(out.content, "beforeafter");
        assert_eq!(out.parts.len(), 4);
        assert_eq!(out.parts[1].media_type(), Some("image/png"));
        assert_eq!(out.parts[1].metadata["filename"], "plot.png");
        assert!(matches!(&out.parts[1].part,Part::Binary(b) if b.data==b"img"));
        assert_eq!(out.parts[3].media_type(), Some("audio/wav"));
        if stream {
            for part in &out.parts {
                assert_eq!(rx.recv().await.as_ref(), Some(part));
            }
        }
        assert_eq!(rx.recv().await, None);
        let saved = serde_json::to_value(Event::response(&out)).unwrap();
        let messages = Event::messages(&[
            serde_json::from_value(saved).unwrap(),
            Event::request("continue"),
        ])
        .unwrap();
        let server = Server::json(first.clone()).await;
        config
            .base_url(&server.url)
            .streaming(false)
            .complete(
                ModelRequest {
                    messages,
                    ..Default::default()
                },
                DeltaSink::default(),
            )
            .await
            .unwrap();
        assert_eq!(server.finish().await.body["contents"][0]["parts"], raw);
    }
}

#[tokio::test]
async fn truncated_media_does_not_turn_into_an_empty_response() {
    let server=Server::stream("data: {\"candidates\":[{\"content\":{\"parts\":[{\"inlineData\":{\"mimeType\":\"image/png\",\"data\":\"aW1\"}}]},\"finishReason\":\"STOP\"}]}\n\n","").await;
    let err = GeminiConfig::new("demo")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url)
        .streaming(true)
        .complete(history(), DeltaSink::default())
        .await
        .unwrap_err();
    server.finish().await;
    assert!(err.to_string().contains("truncated"));
}
