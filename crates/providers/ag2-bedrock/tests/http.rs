use ag2_bedrock::BedrockConfig;
use ag2_core::{DeltaSink, Input, Provider};
use ag2_http::testing::{Server, history, replay};
use aws_credential_types::Credentials;
use aws_smithy_eventstream::frame::write_message_to;
use aws_smithy_types::event_stream::{Header, HeaderValue, Message};
use serde_json::{Value, json};

const MIME: &str = "application/vnd.amazon.eventstream";

fn config(server: &Server) -> BedrockConfig {
    BedrockConfig::new("mock-v1:0")
        .region("us-east-1")
        .http_client(Server::client())
        .base_url(&server.url)
        .api_key("abc")
}

#[tokio::test]
async fn converse_encodes_media_groups_tool_results_and_counts_cache() {
    let server=Server::json(json!({
        "output":{"message":{"role":"assistant","content":[
            {"text":"sun"},{"text":"ny"},{"toolUse":{"toolUseId":"one","name":"weather","input":{"city":"Bali"}}}
        ]}},"stopReason":"tool_use","usage":{"inputTokens":7,"outputTokens":5,"cacheReadInputTokens":9,"cacheWriteInputTokens":2}
    })).await;
    let mut request = history();
    request.messages[1].parts = vec![
        Input::text("Read"),
        Input::document([1, 2], "application/pdf"),
        Input::video([5], "video/mp4"),
    ];
    let mut other = request.messages[3].clone();
    other.tool_call_id = Some("other".into());
    other.parts = vec![Input::image([255], "image/png")];
    request.messages.push(other);
    let response = config(&server)
        .temperature(0.5)
        .additional_fields(json!({"k":2}))
        .complete(request, DeltaSink::default())
        .await
        .unwrap();
    let req = server.finish().await;
    assert!(req.headers.starts_with("POST /model/mock-v1%3A0/converse "));
    assert!(req.headers.contains("authorization: Bearer abc"));
    assert_eq!(req.body["system"][0]["text"], "Be brief");
    assert_eq!(
        req.body["messages"][0]["content"][1]["document"]["source"]["bytes"],
        "AQI="
    );
    assert_eq!(
        req.body["messages"][0]["content"][2]["video"]["format"],
        "mp4"
    );
    assert_eq!(
        req.body["messages"][2]["content"][1]["toolResult"]["content"][0]["image"]["source"]["bytes"],
        "/w=="
    );
    assert_eq!(
        req.body["inferenceConfig"],
        json!({"maxTokens":128,"temperature":0.5})
    );
    assert_eq!(
        req.body["toolConfig"]["tools"][0]["toolSpec"]["name"],
        "weather"
    );
    assert_eq!(req.body["additionalModelRequestFields"]["k"], 2);
    let schema = &req.body["outputConfig"]["textFormat"]["structure"]["jsonSchema"]["schema"];
    let parsed: Value = serde_json::from_str(schema.as_str().unwrap()).unwrap();
    assert_eq!(
        parsed["properties"]["forecast"]["items"]["additionalProperties"],
        false
    );
    assert_eq!(response.tool_calls[0].arguments, json!({"city":"Bali"}));
    assert_eq!(response.usage.total(), 23);
    assert_eq!(response.counters().cache_creation_input_tokens, Some(2));
    assert_eq!(response.counters().cache_read_input_tokens, Some(9));
    assert_eq!(response.counters().total_tokens, Some(23));
    assert_eq!(response.content, "sunny");
    assert_eq!(response.parts, [Input::text("sun"), Input::text("ny")]);
}

#[tokio::test]
async fn credentials_provider_uses_aws_request_signing_and_redacts_secrets() {
    let server = Server::json(
        json!({"output":{"message":{"content":[{"text":"ok"}]}},"stopReason":"end_turn"}),
    )
    .await;
    let credentials = Credentials::new(
        "EXAMPLE",
        "secret-example",
        Some("session-token".into()),
        None,
        "test",
    );
    let provider = config(&server).credentials_provider(credentials);
    assert!(!format!("{provider:?}").contains("secret-example"));
    provider
        .complete(history(), DeltaSink::default())
        .await
        .unwrap();
    let req = server.finish().await;
    assert!(
        req.headers
            .contains("authorization: AWS4-HMAC-SHA256 Credential=EXAMPLE/")
    );
    assert!(req.headers.contains("/us-east-1/bedrock/aws4_request"));
    assert!(req.headers.contains("x-amz-security-token: session-token"));
    assert!(!req.headers.contains("secret-example"));
}

fn frame(name: &'static str, data: Value) -> Vec<u8> {
    let message = Message::new(serde_json::to_vec(&data).unwrap())
        .add_header(Header::new(
            ":message-type",
            HeaderValue::String("event".into()),
        ))
        .add_header(Header::new(":event-type", HeaderValue::String(name.into())));
    let mut bytes = Vec::new();
    write_message_to(&message, &mut bytes).unwrap();
    bytes
}
fn delta(i: u64, data: Value) -> Vec<u8> {
    frame(
        "contentBlockDelta",
        json!({"contentBlockIndex":i,"delta":data}),
    )
}
fn close(i: u64) -> Vec<u8> {
    frame("contentBlockStop", json!({"contentBlockIndex":i}))
}
fn start() -> Vec<u8> {
    frame("messageStart", json!({"role":"assistant"}))
}
fn stop() -> Vec<u8> {
    frame("messageStop", json!({"stopReason":"tool_use"}))
}
fn tool(i: u64) -> Vec<u8> {
    frame(
        "contentBlockStart",
        json!({"contentBlockIndex":i,"start":{"toolUse":{"toolUseId":"call","name":"weather"}}}),
    )
}

#[tokio::test]
async fn split_binary_frames_stream_text_and_preserve_signed_blocks_on_replay() {
    let mut first = [
        start(),
        delta(0, json!({"reasoningContent":{"text":"hidden"}})),
        delta(0, json!({"reasoningContent":{"signature":"proof"}})),
        close(0),
        delta(1, json!({"text":"Hi"})),
    ]
    .concat();
    let mut rest = [
        delta(1, json!({"text":" 👋"})),
        close(1),
        tool(2),
        delta(2, json!({"toolUse":{"input":"{\"n\":"}})),
        delta(2, json!({"toolUse":{"input":"2}"}})),
        close(2),
        stop(),
        frame(
            "metadata",
            json!({"usage":{"inputTokens":11,"outputTokens":6}}),
        ),
    ]
    .concat();
    first.extend(rest.drain(..3));
    let server = Server::bytes("200 OK", MIME, first, rest).await;
    let provider = config(&server).streaming(true);
    let (req, out) = server.incremental(provider).await;
    assert!(
        req.headers
            .starts_with("POST /model/mock-v1%3A0/converse-stream ")
    );
    assert_eq!(out.tool_calls[0].arguments, json!({"n":2}));
    assert_eq!(out.usage.total(), 17);
    let next = Server::json(
        json!({"output":{"message":{"content":[{"text":"ok"}]}},"stopReason":"end_turn"}),
    )
    .await;
    let mut request = replay(out);
    let client = config(&next);
    client
        .complete(request.clone(), DeltaSink::default())
        .await
        .unwrap();
    let replayed = next.finish().await;
    let blocks = &replayed.body["messages"][1]["content"];
    assert_eq!(
        blocks[0]["reasoningContent"]["reasoningText"]["signature"],
        "proof"
    );
    assert_eq!(blocks[1]["text"], "Hi 👋");
    assert_eq!(blocks[2]["toolUse"]["input"]["n"], 2);
    request.messages[2].tool_calls[0].arguments = json!({"n":3});
    assert!(
        client
            .complete(request, DeltaSink::default())
            .await
            .unwrap_err()
            .to_string()
            .contains("incompatible")
    );
}

#[tokio::test]
async fn no_partial_tools_from_malformed_or_truncated_frames() {
    let mut corrupt = start();
    *corrupt.last_mut().unwrap() ^= 1;
    let cases = [
        corrupt,
        [
            start(),
            tool(0),
            delta(0, json!({"toolUse":{"input":"{}"}})),
            stop(),
        ]
        .concat(),
        [
            start(),
            tool(0),
            delta(0, json!({"toolUse":{"input":"{"}})),
            close(0),
            stop(),
        ]
        .concat(),
        [
            start(),
            delta(0, json!({"toolUse":{"input":"{}"}})),
            close(0),
            stop(),
        ]
        .concat(),
        [
            start(),
            delta(0, json!({"text":"hi"})),
            close(0),
            close(0),
            stop(),
        ]
        .concat(),
        [
            start(),
            delta(0, json!({"text":"hi"})),
            close(0),
            stop(),
            vec![1, 2, 3],
        ]
        .concat(),
        [start(), delta(0, json!({"text":"hi"})), close(0)].concat(),
    ];
    for case in cases {
        let server = Server::bytes("200 OK", MIME, case, vec![]).await;
        assert!(
            config(&server)
                .streaming(true)
                .complete(history(), DeltaSink::default())
                .await
                .is_err()
        );
        server.finish().await;
    }
}
