use ag2_ag_ui::{AGUIStream, RunAgentInput};
use ag2_core::{
    Agent, DeltaSink, Error, ModelRequest, ModelResponse, Provider, RegisteredTool, ToolCall,
    ToolRequest, ToolSchema,
};
use ag2_testing::{Step, TestConfig};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use futures::StreamExt;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tower::{ServiceExt, service_fn};

fn input() -> Value {
    json!({"threadId":"thread","runId":"run-1","messages":[{"role":"user","id":"message","content":"hello"}]})
}
async fn events(stream: &AGUIStream<String, TestConfig>, value: Value) -> Vec<Value> {
    stream
        .dispatch(serde_json::from_value(value).unwrap())
        .unwrap()
        .map(|event| serde_json::to_value(event).unwrap())
        .collect()
        .await
}
fn tool(counter: Arc<AtomicUsize>) -> RegisteredTool {
    let schema = ToolSchema {
        name: "send".into(),
        parameters: json!({"type":"object"}),
        ..Default::default()
    };
    RegisteredTool::dynamic(
        schema,
        service_fn(move |_: ToolRequest| {
            counter.fetch_add(1, Ordering::SeqCst);
            async { Ok::<_, Error>(json!("sent")) }
        }),
    )
}

#[tokio::test]
async fn http_capabilities_sse_order_and_private_errors() {
    let mock = TestConfig::new([
        Step::Stream(vec!["hi".into(), "!".into()]),
        Step::Fail("SECRET".into()),
    ])
    .persistent();
    let adapter = AGUIStream::new(Agent::new("web", mock)).queue_capacity(1.try_into().unwrap());
    let router = adapter.router();
    let response = router
        .clone()
        .oneshot(Request::get("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let data: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(data["identity"]["name"], "web");
    assert_eq!(data["tools"]["clientProvided"], true);
    let post = |data: Value| {
        Request::post("/")
            .header("Accept", "fake/type")
            .header("Content-Type", "application/json")
            .body(Body::from(data.to_string()))
            .unwrap()
    };
    let response = router.clone().oneshot(post(input())).await.unwrap();
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    let stream = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|raw| serde_json::from_str::<Value>(raw).unwrap())
        .collect::<Vec<_>>();
    let types = stream
        .iter()
        .map(|e| e["type"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        types,
        [
            "RUN_STARTED",
            "TEXT_MESSAGE_START",
            "TEXT_MESSAGE_CONTENT",
            "TEXT_MESSAGE_CONTENT",
            "TEXT_MESSAGE_END",
            "RUN_FINISHED"
        ]
    );
    assert_eq!(stream[1]["messageId"], stream[4]["messageId"]);
    assert_eq!(stream[2]["delta"], "hi");
    assert_eq!(stream[5]["outcome"]["type"], "success");
    let response = router
        .clone()
        .oneshot(post(json!({"invalid":42})))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let failed = events(&adapter, input()).await;
    assert_eq!(failed[1]["type"], "RUN_ERROR");
    assert!(!format!("{failed:?}").contains("SECRET"));
}

#[tokio::test]
async fn external_tool_request_and_resubmitted_history_do_not_run_local_actions() {
    let call = ToolCall::new("pick", json!({"id":4}));
    let mock = TestConfig::new([Step::from(call.clone()), Step::from("added")]).persistent();
    let counter = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new("web", mock.clone()).tool(tool(counter.clone()));
    let adapter = AGUIStream::new(agent);
    let mut request = input();
    request["tools"] =
        json!([{"name":"pick","description":"select item","parameters":{"type":"object"}}]);
    let response = events(&adapter, request.clone()).await;
    assert_eq!(response[1]["toolCallName"], "pick");
    assert_eq!(response[2]["delta"], r#"{"id":4}"#);
    assert_eq!(response[3]["type"], "TOOL_CALL_END");
    assert_eq!(
        response[4]["outcome"]["pendingToolCallIds"],
        json!([call.id])
    );
    request["runId"] = json!("run-2");
    request["messages"].as_array_mut().unwrap().extend([
        json!({"id":"a","role":"assistant","toolCalls":[
            {"id":call.id,"type":"function","function":{"name":"pick","arguments":"{}"}},
            {"id":"also","type":"function","function":{"name":"send","arguments":"{}"}}
        ]}),
        json!({"id":"b","role":"tool","toolCallId":call.id,"content":"chosen"}),
        json!({"id":"c","role":"tool","toolCallId":"also","content":"recorded"}),
    ]);
    let second = events(&adapter, request.clone()).await;
    assert_eq!(second[1]["type"], "TEXT_MESSAGE_CHUNK");
    assert_eq!(second[1]["delta"], "added");
    let requests = mock.requests();
    assert_eq!(requests[1].messages[2].content, "chosen");
    assert_eq!(counter.load(Ordering::SeqCst), 0);
    request["tools"][0]["name"] = json!("send");
    assert!(
        adapter
            .dispatch(serde_json::from_value(request).unwrap())
            .is_err()
    );
}

#[tokio::test]
async fn authorized_interrupt_is_single_use_and_bound_to_its_thread() {
    let mock = TestConfig::new([
        Step::from(ToolCall::new("send", json!({}))),
        Step::from("ok"),
    ]);
    let counter = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new("web", mock).tool(tool(counter.clone()).approval_required());
    let closed = AGUIStream::new(agent.clone());
    let failure = events(&closed, input()).await;
    assert_eq!(failure.last().unwrap()["code"], "APPROVAL_REQUIRED");
    let adapter = AGUIStream::new(agent).client_approvals(true);
    let first = events(&adapter, input()).await;
    let interrupt = &first.last().unwrap()["outcome"]["interrupts"][0];
    assert_eq!(interrupt["reason"], "tool_call");
    assert_eq!(counter.load(Ordering::SeqCst), 0);
    let mut resume = json!({"threadId":"wrong","runId":"new","parentRunId":"run-1","messages":[],
       "resume":[{"interruptId":interrupt["id"],"status":"resolved","payload":true}]});
    assert!(
        adapter
            .dispatch(serde_json::from_value(resume.clone()).unwrap())
            .is_err()
    );
    resume["threadId"] = json!("thread");
    let after = events(&adapter, resume.clone()).await;
    assert_eq!(after[1]["type"], "TOOL_CALL_RESULT");
    assert_eq!(after[1]["content"], "sent");
    assert_eq!(after.last().unwrap()["outcome"]["type"], "success");
    assert!(
        adapter
            .dispatch(serde_json::from_value(resume).unwrap())
            .is_err()
    );
    assert_eq!(counter.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn typed_media_context_and_snapshot_do_not_overwrite_the_system_prompt() {
    let model = TestConfig::new(["ok"]);
    let adapter = AGUIStream::new(Agent::new("web", model.clone()).prompt("server"));
    let mut data = input();
    data["context"] = json!([{"description":"tab","value":"billing"}]);
    data["state"] = json!({"progress":2});
    data["messages"] = json!([{"role":"system","id":"s","content":"client"},
       {"role":"user","id":"m","content":[{"type":"text","text":"read"},{"type":"custom"},
       {"type":"image","source":{"type":"data","mimeType":"image/png","value":"AQI="}}]}]);
    let out = events(&adapter, data.clone()).await;
    assert_eq!(out[1]["snapshot"]["progress"], 2);
    let messages = &model.requests()[0].messages;
    assert_eq!(messages[0].content, "server");
    assert!(messages[1].content.contains("billing"));
    assert!(messages[1].content.contains("client"));
    assert_eq!(
        messages[1].parts[2],
        ag2_core::Input::image([1, 2], "image/png")
    );
    data["messages"][1]["content"][2]["source"]["value"] = json!("%%%");
    assert!(
        adapter
            .dispatch(serde_json::from_value(data).unwrap())
            .is_err()
    );
}

struct Blocking(Arc<tokio::sync::Notify>);
struct Signal(Arc<tokio::sync::Notify>);
impl Drop for Signal {
    fn drop(&mut self) {
        self.0.notify_one()
    }
}
#[async_trait::async_trait]
impl Provider for Blocking {
    async fn complete(
        &self,
        _request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let _signal = Signal(self.0.clone());
        sink.text("first").await?;
        std::future::pending().await
    }
}
#[tokio::test]
async fn dropped_sse_reader_cancels_the_model_future() {
    let stopped = Arc::new(tokio::sync::Notify::new());
    let adapter = AGUIStream::new(Agent::new("web", Blocking(stopped.clone())));
    let request: RunAgentInput = serde_json::from_value(input()).unwrap();
    let mut run = adapter.dispatch(request).unwrap();
    while let Some(event) = run.next().await {
        if matches!(event, ag2_ag_ui::Event::TextMessageContent { .. }) {
            break;
        }
    }
    drop(run);
    tokio::time::timeout(std::time::Duration::from_secs(8), stopped.notified())
        .await
        .unwrap();
}

#[tokio::test]
async fn version_mismatch_is_a_protocol_error_before_model_execution() {
    let mock = TestConfig::new(["unused"]);
    let adapter = AGUIStream::new(Agent::new("web", mock.clone()));
    let mut request = input();
    request["protocolVersion"] = json!("2.0");
    let stream = events(&adapter, request).await;
    assert_eq!(stream[0]["protocolVersion"], "1.0");
    assert_eq!(stream[1]["code"], "UNSUPPORTED_PROTOCOL_VERSION");
    assert!(mock.requests().is_empty());
}
