use ag2_core::{
    Agent, DeltaSink, Error, Input, Provider, RegisteredTool, ToolRequest, ToolResult,
    tower::service_fn,
};
use ag2_http::testing::{Server, history};
use ag2_openai::OpenAIResponsesConfig;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn frames(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect()
}

fn client(server: &Server) -> OpenAIResponsesConfig {
    OpenAIResponsesConfig::new("mock")
        .http_client(Server::client())
        .api_key("local")
        .base_url(&server.url)
        .streaming(true)
}

fn function() -> Value {
    json!({"type":"function_call","id":"item-1","call_id":"c","name":"weather","arguments":"{}"})
}
fn message(text: &str) -> Value {
    json!({"type":"message","content":[{"type":"output_text","text":text}]})
}
fn terminal(items: Value) -> Value {
    json!({"type":"response.completed","response":{"status":"completed","output":items}})
}

#[tokio::test]
async fn superseded_call_never_reaches_an_agent_tool() {
    let events = [
        json!({"type":"response.output_item.added","output_index":0,"item":function()}),
        terminal(json!([message("no action")])),
    ];
    let server = Server::stream(&frames(&events), "").await;
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let tool = RegisteredTool::dynamic(
        history().tools.remove(0),
        service_fn(move |_: ToolRequest| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok::<_, Error>(ToolResult::new("recorded")) }
        }),
    );
    let chat = Agent::new("desk", client(&server))
        .tool(tool)
        .conversation()
        .unwrap();
    let result = chat.ask("go").await;
    server.finish().await;
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(matches!(result, Err(Error::Provider(_))));
    assert_eq!(chat.history().await.unwrap().len(), 1);
}

async fn reject(events: &[Value]) {
    let server = Server::stream(&frames(events), "").await;
    let result = client(&server)
        .complete(history(), DeltaSink::default())
        .await;
    server.finish().await;
    assert!(matches!(result, Err(Error::Provider(_))), "{result:?}");
    assert!(!format!("{result:?}").contains("private"));
}

#[tokio::test]
async fn a_call_has_one_item_id_call_id_name_and_arguments_for_its_whole_lifetime() {
    let added = json!({"type":"response.output_item.added","output_index":0,"item":function()});
    for field in ["id", "call_id", "name", "arguments"] {
        let mut replacement = function();
        replacement[field] = if field == "arguments" {
            json!(r#"{"private":true}"#)
        } else {
            json!("private")
        };
        reject(&[added.clone(), terminal(json!([replacement]))]).await;
    }
    reject(&[
        added.clone(),
        json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"private","arguments":"{}"}),
        terminal(json!([])),
    ]).await;
    reject(&[
        added.clone(),
        json!({"type":"response.output_text.delta","output_index":0,"delta":"oops"}),
        terminal(json!([])),
    ])
    .await;
    reject(&[
        added.clone(),
        json!({"type":"response.incomplete","response":{"status":"incomplete","output":[function()]}}),
    ]).await;
    reject(&[added, terminal(json!([function(), function()]))]).await;
}

#[tokio::test]
async fn partial_arguments_must_agree_with_the_completed_call() {
    let mut initial = function();
    initial["arguments"] = json!("");
    let added = json!({"type":"response.output_item.added","output_index":0,"item":initial});
    let delta = json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"item-1","delta":"{"});
    reject(&[added.clone(),delta.clone(),json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"\"private\":"}),terminal(json!([function()]))]).await;
    let events = [
        added,
        delta,
        json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"item-1","arguments":"{}"}),
        json!({"type":"response.output_item.done","output_index":0,"item":function()}),
        terminal(json!([function()])),
    ];
    let server = Server::stream(&frames(&events), "").await;
    let result = client(&server)
        .complete(history(), DeltaSink::default())
        .await
        .unwrap();
    server.finish().await;
    assert_eq!(result.tool_calls.len(), 1);
    assert_eq!(result.tool_calls[0].id, "c");
    assert_eq!(result.tool_calls[0].arguments, json!({}));
}

#[tokio::test]
async fn text_waits_for_an_earlier_image_even_when_it_only_finishes_in_the_snapshot() {
    let image = json!({"type":"image_generation_call","id":"img","status":"completed","result":"aW1n","output_format":"webp"});
    for done in [false, true] {
        let mut events = vec![
            json!({"type":"response.output_text.delta","output_index":0,"delta":"first"}),
            json!({"type":"response.image_generation_call.partial_image","output_index":1,"item_id":"img","partial_image_b64":"eA=="}),
            json!({"type":"response.output_text.delta","output_index":2,"delta":"last"}),
        ];
        if done {
            events.push(json!({"type":"response.output_item.done","output_index":1,"item":image}));
        }
        events.push(terminal(json!([message("first"), image, message("last")])));
        let server = Server::stream(&frames(&events), "").await;
        let (sink, mut rx) = DeltaSink::parts_channel(8);
        let result = client(&server).complete(history(), sink).await.unwrap();
        server.finish().await;
        let mut parts = vec![];
        while let Some(part) = rx.recv().await {
            parts.push(part);
        }
        assert_eq!(parts, result.parts);
        assert_eq!(parts[0], Input::text("first"));
        assert_eq!(parts[1].media_type(), Some("image/webp"));
        assert_eq!(parts[2], Input::text("last"));
    }
}
#[tokio::test]
async fn an_item_announcement_alone_cannot_authorize_dispatch() {
    let added = json!({"type":"response.output_item.added","output_index":0,"item":function()});
    reject(&[added.clone(), terminal(json!([]))]).await;
    reject(&[
        added.clone(),
        json!({"type":"response.function_call_arguments.done","output_index":0}),
        terminal(json!([])),
    ])
    .await;
    let mut malformed = function();
    malformed["arguments"] = Value::Null;
    malformed["delta"] = json!("{}");
    reject(&[terminal(json!([malformed]))]).await;
    let mut shifted_call = function();
    shifted_call["id"] = json!("item-2");
    reject(&[terminal(json!([function(), shifted_call]))]).await;
    let completed = json!({"type":"response.output_item.done","output_index":0,"item":function()});
    reject(&[
        added,
        completed,
        json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":" "}),
        terminal(json!([])),
    ])
    .await;
}

#[tokio::test]
async fn parallel_deltas_keep_distinct_indices_and_call_order() {
    let mut second = function();
    second["id"] = json!("i-2");
    second["call_id"] = json!("b");
    second["arguments"] = json!(r#"{"city":"Rome"}"#);
    let events = [
        json!({"type":"response.function_call_arguments.delta","output_index":1,"item_id":"i-2","delta":"{\"city\":"}),
        json!({"type":"response.output_item.done","output_index":0,"item":function()}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"item_id":"i-2","delta":"\"Rome\"}"}),
        terminal(json!([function(), second])),
    ];
    let server = Server::stream(&frames(&events), "").await;
    let result = client(&server)
        .complete(history(), DeltaSink::default())
        .await
        .unwrap();
    server.finish().await;
    assert_eq!(result.tool_calls.len(), 2);
    assert_eq!(result.tool_calls[0].id, "c");
    assert_eq!(result.tool_calls[1].id, "b");
    assert_eq!(result.tool_calls[1].arguments, json!({"city":"Rome"}));
}
