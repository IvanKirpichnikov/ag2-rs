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

data: {"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":0}}}

data: {"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":5,"completion_tokens_details":{"reasoning_tokens":2}}}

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
    assert_eq!(result.counters().thinking_tokens, Some(2));
    assert_eq!(result.counters().cache_read_input_tokens, Some(0));
    assert_eq!(result.counters().total_tokens, None);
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

data: {"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":1,"cache_write_tokens_details":{"ttl_12h_tokens":1}},"output_tokens_details":{"reasoning_tokens":2}},"output":[{"type":"message","content":[{"type":"output_text","text":"Hi 👋"}]}]}}

"#).await;
    let config = OpenAIResponsesConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url)
        .streaming(true);
    let (_, result) = server.incremental(config).await;
    assert_eq!(result.usage.total(), 5);
    assert_eq!(
        result.counters().cache_creation_extended_input_tokens,
        Some(1)
    );
    assert_eq!(result.counters().cache_creation_input_tokens, Some(1));
    assert_eq!(result.counters().thinking_tokens, Some(2));
    assert_eq!(result.counters().total_tokens, Some(5));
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
#[tokio::test]
async fn response_image_is_delivered_once_in_model_order_in_both_modes() {
    use ag2_core::{Event, Part};
    let msg = |text: &str| json!({"type":"message","content":[{"type":"output_text","text":text}]});
    let image = json!({"type":"image_generation_call","id":"img","status":"completed","result":"aW1n","output_format":"webp","size":"1024x1024"});
    let terminal = json!({"status":"completed","output":[msg("first"),image,msg("last")]});
    let events = [
        json!({"type":"response.output_text.delta","output_index":0,"delta":"first"}),
        json!({"type":"response.image_generation_call.partial_image","output_index":1,"partial_image_b64":"eA=="}),
        json!({"type":"response.output_item.done","output_index":1,"item":image}),
        json!({"type":"response.output_text.delta","output_index":2,"delta":"last"}),
        json!({"type":"response.completed","response":terminal}),
    ];
    let sse = |events: &[serde_json::Value]| {
        events
            .iter()
            .map(|e| format!("data: {e}\n\n"))
            .collect::<String>()
    };
    for streaming in [false, true] {
        let server = if streaming {
            Server::stream(&sse(&events[..3]), &sse(&events[3..])).await
        } else {
            Server::json(terminal.clone()).await
        };
        let config = OpenAIResponsesConfig::new("mock")
            .http_client(Server::client())
            .api_key("abc")
            .base_url(&server.url)
            .streaming(streaming);
        let (sink, mut rx) = DeltaSink::parts_channel(5);
        let task = tokio::spawn(async move { config.complete(history(), sink).await.unwrap() });
        let mut streamed = vec![];
        if streaming {
            for _ in 0..2 {
                streamed.push(
                    tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                        .await
                        .unwrap()
                        .unwrap(),
                );
            }
        }
        server.finish().await;
        let result = task.await.unwrap();
        while let Some(part) = rx.recv().await {
            streamed.push(part);
        }
        assert_eq!(result.content, "firstlast");
        assert_eq!(result.parts.len(), 3);
        if streaming {
            assert_eq!(streamed, result.parts);
        } else {
            assert!(streamed.is_empty());
        }
        assert_eq!(result.parts[1].metadata["id"], "img");
        assert_eq!(result.parts[1].metadata["size"], "1024x1024");
        assert_eq!(result.parts[1].media_type(), Some("image/webp"));
        assert!(matches!(&result.parts[1].part,Part::Binary(b) if b.data==b"img"));
        let archive = serde_json::to_string(&Event::response(&result)).unwrap();
        assert_eq!(
            serde_json::from_str::<Event>(&archive)
                .unwrap()
                .output_parts()
                .unwrap(),
            result.parts
        );
    }
}

#[tokio::test]
async fn preview_without_a_finished_image_is_an_error() {
    let server=Server::stream("data: {\"type\":\"response.image_generation_call.partial_image\",\"output_index\":0}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n","").await;
    let err = OpenAIResponsesConfig::new("mock")
        .http_client(Server::client())
        .api_key("abc")
        .base_url(&server.url)
        .streaming(true)
        .complete(history(), DeltaSink::default())
        .await
        .unwrap_err();
    server.finish().await;
    assert!(err.to_string().contains("incomplete image"));
}

#[tokio::test]
async fn chat_reassembles_audio_before_publishing_a_part() {
    use ag2_core::Part;
    for streaming in [false, true] {
        let chunks = [
            json!({"id":"clip","data":"Y","transcript":"Hel"}),
            json!({"data":"WJj","transcript":"lo"}),
        ];
        let wire=chunks.iter().enumerate().map(|(i,audio)|{
            let event=json!({"choices":[{"delta":{"audio":audio},"finish_reason":if i==1{Some("stop")}else{None}}]});
            format!("data: {event}\n\n")
        }).collect::<String>();
        let server = if streaming {
            Server::stream(&wire, "").await
        } else {
            Server::json(json!({"choices":[{"message":{"audio":{"id":"clip","data":"YWJj","transcript":"Hello"}}}]})).await
        };
        let (sink, mut parts) = DeltaSink::parts_channel(2);
        let response = OpenAICompletionsConfig::new("mock")
            .http_client(Server::client())
            .api_key("abc")
            .base_url(&server.url)
            .extra_body(json!({"audio":{"format":"wav"}}))
            .streaming(streaming)
            .complete(history(), sink)
            .await
            .unwrap();
        server.finish().await;
        assert_eq!(response.parts.len(), 1);
        let part = &response.parts[0];
        assert_eq!(part.metadata["transcript"], "Hello");
        assert_eq!(part.metadata["id"], "clip");
        assert_eq!(part.media_type(), Some("audio/wav"));
        assert!(matches!(&part.part,Part::Binary(b) if b.data==b"abc"));
        if streaming {
            assert_eq!(parts.recv().await.as_ref(), Some(part));
        }
        assert_eq!(parts.recv().await, None);
    }
}
