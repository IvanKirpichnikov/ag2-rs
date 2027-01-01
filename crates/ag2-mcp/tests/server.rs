use ag2_core::Agent;
use ag2_mcp::{CONVERSATION_KEY, McpServer};
use ag2_testing::{Step, TestConfig};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, RoleClient, ServerHandler, ServiceExt,
    model::{CallToolRequestParams, CallToolResult},
    service::{RunningService, ServiceError},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

type Client = RunningService<RoleClient, ()>;

async fn connect(server: impl ServerHandler) -> Client {
    let (a, b) = tokio::io::duplex(8192);
    tokio::spawn(async move {
        server.serve(a).await.unwrap().waiting().await.unwrap();
    });
    ().serve_with_lifecycle(
        b,
        ClientLifecycleMode::Discover {
            preferred_versions: vec![rmcp::model::ProtocolVersion::LATEST],
        },
    )
    .await
    .unwrap()
}
async fn ask(client: &Client, args: Value) -> Result<CallToolResult, ServiceError> {
    client
        .call_tool(
            CallToolRequestParams::new("ask").with_arguments(args.as_object().unwrap().clone()),
        )
        .await
}
fn handle(result: &CallToolResult) -> &str {
    result.meta.as_ref().unwrap().0[CONVERSATION_KEY]
        .as_str()
        .unwrap()
}

#[tokio::test]
async fn stateless_ask_validates_arguments_and_isolates_calls() {
    let model = TestConfig::new(["hello", "follow-up"]);
    let client = connect(McpServer::new(Agent::new("greeter", model.clone())).stateless()).await;
    let tools = client.list_all_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "ask");
    assert!(tools[0].output_schema.is_none());
    assert!(
        tools[0].input_schema["properties"]
            .get("conversation")
            .is_none()
    );
    for bad in [
        json!({}),
        json!({"message":3}),
        json!({"message":"x","extra":false}),
        json!({"message":"x","conversation":"other"}),
        json!({"message":"","context":null}),
    ] {
        assert!(ask(&client, bad).await.is_err());
    }
    assert!(model.requests().is_empty());
    let first = ask(&client, json!({"message":"one","context":"facts"}))
        .await
        .unwrap();
    let another = ask(&client, json!({"message":"two"})).await.unwrap();
    assert_eq!(first.content[0].as_text().unwrap().text, "hello");
    assert!(first.meta.is_none());
    assert_eq!(another.content[0].as_text().unwrap().text, "hello");
    assert_eq!(
        model.requests()[0].messages[0].content,
        "Context:\nfacts\none"
    );
    assert_eq!(model.requests()[1].messages.len(), 1);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn conversations_continue_in_isolation_and_expire_on_eviction() {
    let model = TestConfig::new(["one", "two", "three"]);
    let server = McpServer::new(Agent::new("agent", model.clone()))
        .conversations(2.try_into().unwrap(), None);
    let client = connect(server).await;
    let a = ask(&client, json!({"message":"A"})).await.unwrap();
    let b = ask(&client, json!({"message":"B"})).await.unwrap();
    assert_ne!(handle(&a), handle(&b));
    assert!(a.content[1].as_text().unwrap().text.contains(handle(&a)));
    let continued = ask(
        &client,
        json!({"message":"again","conversation":handle(&a)}),
    )
    .await
    .unwrap();
    assert_eq!(handle(&continued), handle(&a));
    assert_eq!(continued.content[0].as_text().unwrap().text, "two");
    assert_eq!(model.requests()[2].messages[0].content, "A");
    ask(&client, json!({"message":"C"})).await.unwrap();
    assert!(
        ask(
            &client,
            json!({"message":"again","conversation":handle(&b)})
        )
        .await
        .is_err()
    );
    assert!(
        ask(
            &client,
            json!({"message":"again","conversation":handle(&a)})
        )
        .await
        .is_ok()
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn expired_handles_never_address_new_conversations() {
    let model = TestConfig::new(["ok"]);
    let server = McpServer::new(Agent::new("agent", model.clone()))
        .conversations(1.try_into().unwrap(), Some(Duration::ZERO));
    let client = connect(server).await;
    let first = ask(&client, json!({"message":"one"})).await.unwrap();
    assert!(
        ask(
            &client,
            json!({"message":"two","conversation":handle(&first)})
        )
        .await
        .is_err()
    );
    assert_eq!(model.requests().len(), 1);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn object_output_is_advertised_and_handles_stay_out_of_it() {
    #[derive(Deserialize, schemars::JsonSchema)]
    #[allow(dead_code)]
    struct Answer {
        value: u32,
    }
    let agent =
        Agent::new("solver", TestConfig::new([r#"{"value":7}"#])).response_schema::<Answer>();
    let client = connect(McpServer::new(agent).conversations(1.try_into().unwrap(), None)).await;
    let schema = client
        .list_all_tools()
        .await
        .unwrap()
        .pop()
        .unwrap()
        .output_schema
        .unwrap();
    assert_eq!(schema["properties"]["value"]["type"], "integer");
    let reply = ask(&client, json!({"message":"sum"})).await.unwrap();
    assert_eq!(
        reply.structured_content.as_ref().unwrap(),
        &json!({"value":7})
    );
    assert!(!handle(&reply).is_empty());
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn provider_failures_are_reported_without_internal_details() {
    let agent = Agent::new(
        "solver",
        TestConfig::new([Step::Fail("private details".into())]),
    );
    let client = connect(McpServer::new(agent)).await;
    let reply = ask(&client, json!({"message":"query"})).await.unwrap();
    assert_eq!(reply.is_error, Some(true));
    assert!(!serde_json::to_string(&reply).unwrap().contains("private"));
    client.cancel().await.unwrap();
}
#[tokio::test]
async fn legacy_handshake_reuses_one_conversation_per_connection() {
    let model = TestConfig::new(["a", "b"]);
    let server = McpServer::new(Agent::new("agent", model.clone()));
    let mut ids = Vec::new();
    for _ in 0..2 {
        let (a, b) = tokio::io::duplex(8192);
        let service = server.clone();
        let task =
            tokio::spawn(async move { service.serve(a).await.unwrap().waiting().await.unwrap() });
        let client = ().serve(b).await.unwrap();
        let first = ask(&client, json!({"message":"first"})).await.unwrap();
        let next = ask(&client, json!({"message":"follow-up"})).await.unwrap();
        assert_eq!(handle(&first), handle(&next));
        assert_eq!(next.content[0].as_text().unwrap().text, "b");
        ids.push(handle(&first).to_owned());
        client.cancel().await.unwrap();
        task.await.unwrap();
    }
    assert_ne!(ids[0], ids[1]);
    assert_eq!(
        model
            .requests()
            .iter()
            .map(|r| r.messages.len())
            .collect::<Vec<_>>(),
        [1, 3, 1, 3]
    );
}
