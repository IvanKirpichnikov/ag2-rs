use ag2_core::{DeltaSink, Provider, Usage};
use ag2_http::testing::{Server, history, replay};
use ag2_openai::{OpenAICompletionsConfig, OpenAIResponsesConfig};
use serde_json::json;

#[tokio::test]
async fn chat_history_schema_and_usage() {
    let server = Server::json(json!({
        "id":"completion","model":"resolved","choices":[{"message":{
            "content":"calling","tool_calls":[{"id":"new","function":{"name":"weather","arguments":"{\"city\":\"Rome\"}"}}]
        },"finish_reason":"tool_calls"}],
        "usage":{"prompt_tokens":12,"completion_tokens":9}
    })).await;
    let config = OpenAICompletionsConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(format!("{}/v1/", server.url))
        .temperature(0.5)
        .max_output_tokens(512);
    let result = config
        .complete(history(), DeltaSink::default())
        .await
        .unwrap();
    let request = server.finish().await;
    assert!(request.headers.starts_with("POST /v1/chat/completions "));
    assert!(request.headers.contains("authorization: Bearer abc"));
    let body = request.body;
    assert_eq!(
        body["messages"][0],
        json!({"role":"system","content":"Be brief"})
    );
    assert_eq!(
        body["messages"][2]["tool_calls"][0],
        json!({"type":"function","id":"old",
        "function":{"name":"weather","arguments":"{\"city\":\"Lima\"}"}})
    );
    assert_eq!(
        body["messages"][3],
        json!({"role":"tool","content":"sunny","tool_call_id":"old"})
    );
    assert_eq!(body["max_completion_tokens"], 128);
    assert_eq!(body["tools"][0]["function"]["name"], "weather");
    assert_eq!(body["temperature"], 0.5);
    assert_eq!(body["stream"], false);
    let schema = &body["response_format"]["json_schema"];
    assert_eq!(schema["strict"], true);
    let nested = &schema["schema"]["properties"]["forecast"]["items"];
    assert_eq!(nested["required"], json!(["day"]));
    assert_eq!(nested["additionalProperties"], false);
    assert_eq!(result.tool_calls[0].arguments, json!({"city":"Rome"}));
    assert_eq!(result.metadata["response_id"], "completion");
    assert_eq!(result.content, "calling");
    assert_eq!(
        result.usage,
        Usage {
            input_tokens: 12,
            output_tokens: 9
        }
    );
}

#[tokio::test]
async fn chat_stream_reassembles_parallel_calls_and_trailing_usage() {
    let server = Server::stream(
        ": ping\r\n\r\ndata: {\"choices\":[\r\ndata: {\"delta\":{\"content\":\"Hi\"}}]}\r\n\r\n",
        r#"data: {"choices":[{"delta":{"content":" 👋","tool_calls":[{"index":1,"id":"b","function":{"name":"moon","arguments":"{}"}},{"index":0,"id":"a","function":{"name":"sun","arguments":"{\"n\":"}}]}}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"7}"}}]},"finish_reason":"tool_calls"}]}

data: {"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":5}}

data: [DONE]

"#).await;
    let config = OpenAICompletionsConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url)
        .streaming(true);
    let (request, result) = server.incremental(config).await;
    assert_eq!(request.body["stream_options"]["include_usage"], true);
    assert_eq!(result.usage.total(), 12);
    assert_eq!(result.tool_calls.len(), 2);
    assert_eq!(result.tool_calls[0].arguments, json!({"n":7}));
    assert_eq!(result.tool_calls[1].name, "moon");
    assert_eq!(result.metadata["finish_reason"], "tool_calls");
}

#[tokio::test]
async fn responses_reasoning_call_and_result_replay() {
    let reasoning = json!({"type":"reasoning","encrypted_content":"opaque","summary":[]});
    let server = Server::json(json!({"status":"completed","output":[reasoning,
        {"type":"function_call","call_id":"c","name":"weather","arguments":"{}"}],
        "usage":{"input_tokens":11,"output_tokens":5}}))
    .await;
    let config = OpenAIResponsesConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url)
        .extra_body(json!({"store":false}));
    let first = config
        .complete(history(), DeltaSink::default())
        .await
        .unwrap();
    let request = server.finish().await;
    assert!(request.headers.starts_with("POST /responses "));
    let body = request.body;
    assert_eq!(body["instructions"], "Be brief");
    assert_eq!(body["input"][0]["content"], "Weather?");
    assert_eq!(body["input"][1]["arguments"], "{\"city\":\"Lima\"}");
    assert_eq!(
        body["input"][2],
        json!({"type":"function_call_output","call_id":"old","output":"sunny"})
    );
    assert_eq!(body["tools"][0]["name"], "weather");
    assert_eq!(body["text"]["format"]["type"], "json_schema");
    assert_eq!(body["max_output_tokens"], 128);
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(first.usage.total(), 16);
    let server = Server::json(
        json!({"output":[{"type":"message","content":[{"type":"output_text","text":"rain"}]}]}),
    )
    .await;
    let reply = config
        .base_url(&server.url)
        .complete(replay(first), DeltaSink::default())
        .await
        .unwrap();
    let request = server.finish().await;
    assert_eq!(request.body["input"][1], reasoning);
    assert_eq!(request.body["input"][2]["call_id"], "c");
    assert_eq!(request.body["input"][3]["call_id"], "c");
    assert_eq!(reply.content, "rain");
}

#[tokio::test]
async fn responses_stream_reconciles_final_output_without_duplication() {
    let server = Server::stream("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Hi\"}\n\n",
        r#"data: {"type":"response.output_text.delta","delta":" 👋"}

data: {"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"c","name":"weather","arguments":""}}

data: {"type":"response.function_call_arguments.delta","output_index":1,"delta":"{"}

data: {"type":"response.function_call_arguments.delta","output_index":1,"delta":"}"}

data: {"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":2,"output_tokens":3},"output":[{"type":"message","content":[{"type":"output_text","text":"Hi 👋"}]}]}}

"#).await;
    let config = OpenAIResponsesConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url)
        .streaming(true);
    let (_, result) = server.incremental(config).await;
    assert_eq!(result.usage.total(), 5);
    assert_eq!(result.tool_calls.len(), 1);
    assert_eq!(result.tool_calls[0].arguments, json!({}));
    assert_eq!(result.tool_calls[0].id, "c");
}

#[tokio::test]
async fn no_credentials_or_server_body_in_diagnostics() {
    let server = Server::start(
        "401 Unauthorized",
        "application/json",
        r#"{"error":{"message":"secret"}}"#.into(),
        String::new(),
    )
    .await;
    let config = OpenAIResponsesConfig::new("mock")
        .http_client(Server::client())
        .api_key("secret")
        .base_url(&server.url);
    assert!(!format!("{config:?}").contains("secret"));
    let error = config
        .complete(history(), DeltaSink::default())
        .await
        .unwrap_err();
    server.finish().await;
    assert!(error.to_string().contains("401"));
    assert!(!format!("{error:?}").contains("secret"));
}

#[tokio::test]
async fn invalid_function_arguments_do_not_become_empty_calls() {
    let server = Server::json(json!({"choices":[{"message":{
        "tool_calls":[{"id":"bad","function":{"name":"weather","arguments":"{"}}]
    }}]}))
    .await;
    let config = OpenAICompletionsConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url);
    let error = config
        .complete(history(), DeltaSink::default())
        .await
        .unwrap_err();
    server.finish().await;
    assert!(error.to_string().contains("arguments"));
}
#[tokio::test]
async fn chat_and_responses_encode_ordered_attachments_and_file_references() {
    use ag2_core::{Input, Message, ModelRequest, Role};
    let msg = Message::from_parts(
        Role::User,
        vec![
            Input::text("look"),
            Input::image(b"img", "image/png"),
            Input::audio(b"mp3", "audio/mpeg"),
            Input::document(b"pdf", "application/pdf"),
            Input::image_url("https://example.com/image.jpg"),
            Input::file_id("file-A", Some("doc.pdf".into())),
        ],
    );
    let request = ModelRequest {
        messages: vec![msg],
        ..Default::default()
    };
    let server = Server::json(json!({"choices":[{"message":{"content":"yes"}}]})).await;
    OpenAICompletionsConfig::new("mock")
        .http_client(Server::client())
        .base_url(&server.url)
        .api_key("key")
        .complete(request.clone(), DeltaSink::default())
        .await
        .unwrap();
    let parts = &server.finish().await.body["messages"][0]["content"];
    assert_eq!(parts[0], json!({"type":"text","text":"look"}));
    assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,aW1n");
    assert_eq!(
        parts[2]["input_audio"],
        json!({"data":"bXAz","format":"mp3"})
    );
    assert_eq!(parts[3]["file"]["filename"], "file.pdf");
    assert_eq!(
        parts[4]["image_url"]["url"],
        "https://example.com/image.jpg"
    );
    assert_eq!(parts[5]["file"]["file_id"], "file-A");

    let server=Server::json(json!({"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"yes"}]}]})).await;
    OpenAIResponsesConfig::new("mock")
        .http_client(Server::client())
        .base_url(&server.url)
        .api_key("key")
        .complete(request, DeltaSink::default())
        .await
        .unwrap();
    let parts = &server.finish().await.body["input"][0]["content"];
    assert_eq!(parts[0]["type"], "input_text");
    assert_eq!(parts[1]["image_url"], "data:image/png;base64,aW1n");
    assert_eq!(parts[2]["audio_url"], "data:audio/mpeg;base64,bXAz");
    assert_eq!(parts[3]["file_data"], "data:application/pdf;base64,cGRm");
    assert_eq!(parts[4]["type"], "input_image");
    assert_eq!(parts[5], json!({"type":"input_file","file_id":"file-A"}));
}
