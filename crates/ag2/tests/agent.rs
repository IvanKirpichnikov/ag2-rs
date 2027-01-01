use ag2::{Agent, Error, Event, ModelResponse, RegisteredTool, Role, ToolCall, tool};
use ag2_testing::{Step, TestConfig};
use serde_json::json;

#[tool]
/// Add two integers.
async fn add(x: i32, y: i32) -> i32 {
    x + y
}

#[tokio::test]
async fn executes_a_tool_and_preserves_history() {
    let config = TestConfig::new([
        Step::from(ToolCall::new("add", json!({"x":2,"y":3}))),
        Step::from("5"),
        Step::from("10"),
        Step::from("new"),
    ])
    .persistent();
    let agent = Agent::new("calculator", config.clone())
        .tool(add)
        .prompt("Calculate.");
    let reply = agent.ask("sum?").await.unwrap();
    assert_eq!(reply.content, "5");
    let follow = reply.ask_as::<u32>("double it").await.unwrap();
    assert_eq!(follow.content, 10);
    let next = agent.ask("fresh").await.unwrap();
    assert_ne!(reply.conversation.id(), next.conversation.id());
    let requests = config.requests();
    assert_eq!(requests[1].messages[3].role, Role::Tool);
    assert_eq!(requests[1].messages[3].content, "5");
    assert_eq!(requests[0].tools[0].description, "Add two integers.");
    assert_eq!(requests[2].messages.len(), 6);
    assert_eq!(requests[3].messages.len(), 2);
    assert_eq!(
        requests[2].response_schema.as_ref().unwrap()["properties"]["data"]["type"],
        "integer"
    );
    assert!(matches!(
        reply.history().await.unwrap()[3],
        Event::ToolCall(_)
    ));
    reply.conversation.close().await;
    assert!(matches!(reply.ask("closed").await, Err(Error::Closed)));
}
#[tokio::test]
async fn pending_approval_is_bound_to_the_actual_tool_batch() {
    let call = ToolCall::new("add", json!({"x":2,"y":3}));
    let config = TestConfig::new([
        ModelResponse::calls(vec![call]),
        ModelResponse::text("answer"),
    ]);
    let agent =
        Agent::new("approver", config.clone()).tool(RegisteredTool::new(add).approval_required());
    let Err(Error::ApprovalRequired(pending)) = agent.ask("sum?").await else {
        panic!()
    };
    let mut forged = (*pending).clone();
    forged.calls[0].arguments = json!({"x":0,"y":0});
    assert!(agent.approve(forged, true).await.is_err());
    let reply = agent.approve((*pending).clone(), true).await.unwrap();
    assert_eq!(reply.content, "answer");
    assert_eq!(config.requests()[1].messages[2].content, "5");
    assert!(agent.approve(*pending, true).await.is_err());
}

#[cfg(feature = "fs")]
#[tokio::test]
async fn restarted_workers_cannot_both_approve_the_same_batch() {
    use ag2::storage::FsHistory;
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let worker = |config| {
        Agent::new("approver", config)
            .history(Arc::new(FsHistory::new(dir.path())))
            .tool(RegisteredTool::new(add).approval_required())
    };
    let pending = {
        let agent = worker(TestConfig::new([ToolCall::new(
            "add",
            json!({"x":3, "y":4}),
        )]));
        let Err(Error::ApprovalRequired(pending)) = agent.ask("sum?").await else {
            panic!()
        };
        serde_json::to_string(&pending).unwrap()
    };
    let first = worker(TestConfig::new(["seven"]));
    let second = worker(TestConfig::new(["seven"]));
    let (a, b) = tokio::join!(
        first.approve(serde_json::from_str(&pending).unwrap(), true),
        second.approve(serde_json::from_str(&pending).unwrap(), true),
    );
    let (reply, rejected) = match (a, b) {
        (Ok(reply), Err(error)) | (Err(error), Ok(reply)) => (reply, error),
        _ => panic!("exactly one worker must approve"),
    };
    assert!(matches!(rejected, Error::Config(_)));
    assert_eq!(reply.body, "seven");
    assert_eq!(
        reply
            .history()
            .await
            .unwrap()
            .iter()
            .filter(|e| matches!(e, Event::ToolResult(_)))
            .count(),
        1
    );
    reply.conversation.close().await;
}

#[tokio::test]
async fn approval_handler_can_deny_inline() {
    let model = TestConfig::new([
        Step::from(ToolCall::new("add", json!({"x":2,"y":3}))),
        Step::from("stopped"),
    ]);
    let agent = Agent::new("approver", model.clone())
        .tool(RegisteredTool::new(add).approval_required())
        .approval_handler(ag2::tower::service_fn(|call: ToolCall| async move {
            assert_eq!(call.name, "add");
            Ok(false)
        }));
    let response = agent.ask("sum?").await.unwrap();
    assert_eq!(response.body, "stopped");
    assert_eq!(
        model.requests()[1].messages[2].content,
        "Tool call denied by user"
    );
}
